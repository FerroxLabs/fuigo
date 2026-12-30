use std::{path::Path, process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, ensure};
use fuigo_mcp::{
    acp_transport::AcpReverseInvoker,
    servers::{McpClient, McpClientTimeoutOverrides},
};
use futures::{FutureExt as _, future::Shared};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{sleep, timeout};
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::desktop::{Desktop, Target};
use crate::{install, lock::ScreenLock};

pub struct Session {
    _on_drop: DropGuard,
    desktop: Desktop,
    child: Arc<Mutex<Child>>,
    stopped: Shared<oneshot::Receiver<Stopped>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stopped {
    pub certain: bool,
    pub free: bool,
}

impl Stopped {
    pub fn warning(&self) -> Option<&'static str> {
        (!self.free)
            .then_some("A key or mouse button may still be pressed in the controlled window.")
    }
}

fn spawn(driver: &Path, private_dir: &Path, front: bool) -> Result<Child> {
    ensure!(
        driver.is_absolute() && private_dir.is_absolute(),
        "Expected absolute desktop paths"
    );
    let home = fuigo_dirs::home_dir()
        .filter(|path| path.is_absolute())
        .context("Cannot find the home directory for desktop applications")?;
    let mut cmd = Command::new(driver);
    fuigo_tty_utils::detach_command(&mut cmd);
    fuigo_tty_utils::kill_on_parent_death_std(cmd.as_std_mut());
    cmd.args([
        "mcp",
        "--direct",
        "--image-format",
        "jpeg",
        "--image-quality",
        "70",
    ])
    .current_dir(&home)
    .env_clear();
    if front {
        cmd.arg("--foreground");
    }
    let inherit: &[&str] = match std::env::consts::OS {
        "linux" => &[
            "PATH",
            "LANG",
            "DISPLAY",
            "XAUTHORITY",
            "WAYLAND_DISPLAY",
            "WAYLAND_SOCKET",
            "XDG_SESSION_TYPE",
            "XDG_CURRENT_DESKTOP",
            "XDG_SESSION_DESKTOP",
            "DESKTOP_SESSION",
            "DBUS_SESSION_BUS_ADDRESS",
            "DBUS_SYSTEM_BUS_ADDRESS",
            "AT_SPI_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_DATA_DIRS",
            "SWAYSOCK",
            "HYPRLAND_INSTANCE_SIGNATURE",
            "NIRI_SOCKET",
            "UMBRIEL_SOCKET",
            "LIBEI_SOCKET",
        ],
        "windows" => &["PATH", "SystemRoot", "WINDIR", "ProgramData", "APPDATA"],
        _ => &["PATH", "LANG"],
    };
    for key in inherit.iter().copied().chain([
        "HOME",
        "USERPROFILE",
        "LOCALAPPDATA",
        "TMPDIR",
        "TEMP",
        "TMP",
    ]) {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    #[cfg(target_os = "linux")]
    if std::env::var_os("XAUTHORITY").is_none() {
        let file = home.join(".Xauthority");
        if file.is_file() {
            cmd.env("XAUTHORITY", file);
        }
    }
    cmd.env("CUA_DRIVER_RS_HOME", private_dir)
        .env("CUA_DRIVER_TELEMETRY_HOME", private_dir)
        .envs(install::desktop_env())
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fuigo_tty_utils::null_stdio());
    #[allow(
        clippy::disallowed_methods,
        reason = "Stop must end only this child by its handle"
    )]
    let child = cmd.spawn();
    child.context("Could not start desktop driver")
}

#[cfg(windows)]
fn desktop_job(child: &Child) -> Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    // SAFETY: We own the new job and borrow the live driver handle for assignment.
    unsafe {
        let job = CreateJobObjectW(None, windows::core::PCWSTR::null())?;
        let owned = OwnedHandle::from_raw_handle(job.0);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        // Apps opened by the driver belong to the person and must survive it.
        limits.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            std::mem::size_of_val(&limits) as u32,
        )?;
        AssignProcessToJobObject(job, HANDLE(child.raw_handle().context("Desktop exited")?))?;
        Ok(owned)
    }
}

struct Pipes {
    input: ChildStdin,
    output: Lines<BufReader<ChildStdout>>,
}

impl Pipes {
    async fn reply(&mut self, id: &Value) -> Result<Value> {
        while let Some(line) = self.output.next_line().await? {
            let reply: Value = serde_json::from_str(&line)?;
            if reply["id"] == *id && reply["jsonrpc"] == "2.0" && reply.get("method").is_none() {
                return Ok(reply);
            }
        }
        Err(anyhow!("Desktop driver disconnected"))
    }
}

struct Driver {
    pipes: Mutex<Pipes>,
    stop: CancellationToken,
}

#[async_trait::async_trait]
impl AcpReverseInvoker for Driver {
    async fn invoke(&self, _: &str, message: Value, limit: Duration) -> Result<Value, String> {
        // Only initialize permits the driver's metadata-free Stop on this connection.
        if message["method"] == "server/discover" {
            return Err("Desktop requires initialize".into());
        }
        let line = format!("{message}\n");
        let mut pipes = self.pipes.try_lock().map_err(|_| "Desktop busy")?;
        if self.stop.is_cancelled() {
            return Err("Desktop stopped".into());
        }
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err("uncertain".into()),
            _ = sleep(limit) => {
                self.stop.cancel();
                Err("uncertain".into())
            },
            result = async {
                pipes.input.write_all(line.as_bytes()).await.map_err(|_| "uncertain")?;
                let reply = pipes.reply(&message["id"]).await.map_err(|_| "uncertain")?;
                if message["method"] == "initialize" && reply.get("result").is_some() {
                    // The reverse bridge forwards requests only.
                    pipes.input.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
                        .await.map_err(|_| "Desktop initialization failed")?;
                }
                Ok(reply)
            } => result,
        }
    }
}

impl Driver {
    async fn request_stop(&self) -> Result<()> {
        let mut pipes = self.pipes.lock().await;
        let request = json!({"jsonrpc":"2.0","id":"stop","method":"stop","params":{}});
        pipes
            .input
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        let reply = pipes.reply(&request["id"]).await?;
        ensure!(
            reply.get("error").is_none() && reply["result"]["stopped"] == true,
            "Unconfirmed Stop"
        );
        Ok(())
    }
}

impl Session {
    pub async fn start(driver: &Path, private_dir: &Path, front: bool) -> Result<Self> {
        Self::start_cancellable(driver, private_dir, front, CancellationToken::new()).await
    }

    pub async fn start_cancellable(
        driver: &Path,
        private_dir: &Path,
        front: bool,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let mut child = install::retry_spawn(&cancel, "Desktop stopped", || {
            spawn(driver, private_dir, front)
        })
        .await?;
        #[cfg(windows)]
        let job = desktop_job(&child)?;
        let pipes = Pipes {
            input: child.stdin.take().context("Missing desktop input")?,
            output: BufReader::new(child.stdout.take().context("Missing desktop output")?).lines(),
        };
        let stop = CancellationToken::new();
        let driver = Arc::new(Driver {
            pipes: Mutex::new(pipes),
            stop: stop.clone(),
        });
        let client = McpClient::new_acp(
            "desktop".into(),
            "desktop".into(),
            driver.clone(),
            Some(&McpClientTimeoutOverrides {
                tool_timeout_sec: Some(120),
                ..Default::default()
            }),
            None,
        );
        let mut desktop = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                stop.cancel();
                child.kill().await.context("Desktop startup exit uncertain")?;
                return Err(anyhow!("Desktop stopped"));
            }
            result = async {
                let service = client
                    .ensure_initialized()
                    .await
                    .map_err(|_| anyhow!("Desktop handshake failed"))?;
                timeout(Duration::from_secs(10), Desktop::open(service))
                    .await
                    .context("Desktop tools timed out")?
            } => result?,
        };
        desktop.stopped = stop.clone();
        let (report, stopped) = oneshot::channel();
        // Only macOS confines strict background input to the target PID.
        let isolated = !front && cfg!(target_os = "macos");
        let lock = ScreenLock::watch_input(isolated)?;
        let child = Arc::new(Mutex::new(child));
        let process = child.clone();
        tokio::spawn(async move {
            #[cfg(windows)]
            let _job = job;
            driver.stop.cancelled().await;
            let mut child = process.lock().await;
            let (exited, certain) = if child.id().is_none() {
                (true, false)
            } else {
                let answer = timeout(Duration::from_secs(1), driver.request_stop()).await;
                if answer.is_ok() {
                    sleep(Duration::from_millis(150)).await;
                }
                let exited = child.kill().await.is_ok();
                (exited, exited && matches!(answer, Ok(Ok(()))))
            };
            let free = match lock {
                Some(lock) if !isolated => lock.finish(certain),
                _ => certain || (isolated && exited),
            };
            let _ = report.send(Stopped { certain, free });
        });
        Ok(Self {
            _on_drop: stop.drop_guard(),
            desktop,
            child,
            stopped: stopped.shared(),
        })
    }

    pub fn exited(&self) -> bool {
        self.child
            .try_lock()
            .is_ok_and(|mut child| matches!(child.try_wait(), Ok(Some(_))))
    }

    pub fn is_stopped(&self) -> bool {
        self.desktop.stopped.is_cancelled()
    }

    pub fn with_target(mut self, target: &Arc<Mutex<Target>>) -> Self {
        self.desktop.target = target.clone();
        self
    }

    pub fn desktop(&self) -> &Desktop {
        &self.desktop
    }

    pub async fn stop(&self) -> Stopped {
        self.desktop.stopped.cancel();
        self.stopped.clone().await.unwrap_or_default()
    }

    pub async fn close(self) -> Stopped {
        self.stop().await
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, windows))]
#[tokio::test]
async fn desktop_retries_a_briefly_locked_executable() {
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let driver = dir.path().join("driver.exe");
    let scan = File::options()
        .write(true)
        .create_new(true)
        .share_mode(0)
        .open(&driver)
        .unwrap();
    let start = Session::start(&driver, dir.path(), false);
    tokio::pin!(start);
    assert!(futures::poll!(&mut start).is_pending());
    drop(scan);
    std::fs::rename(&driver, dir.path().join("unlocked.exe")).unwrap();
    let error = start.await.err().unwrap();
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::NotFound
    );
}

#[cfg(windows)]
#[tokio::test]
async fn desktop_job_ends_the_driver_with_input_still_open() {
    let mut child = Command::new("cmd.exe")
        .args(["/D", "/Q"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let _input = child.stdin.take().unwrap();
    let job = desktop_job(&child).unwrap();
    assert!(child.try_wait().unwrap().is_none());
    drop(job);
    // Ending in time is the proof: Windows reports exit code 0 for a process ended by closing its job
    timeout(Duration::from_secs(3), child.wait())
        .await
        .unwrap()
        .unwrap();
}

#[cfg(all(test, unix))]
mod startup_tests {
    use std::fs;

    use nix::{
        errno::Errno,
        unistd::{Pid, getsid},
    };

    use super::*;

    fn fixture(dir: &Path, program: &str) -> std::path::PathBuf {
        let path = dir.join("driver");
        crate::write_program(&path, &format!("#!/usr/bin/env python3\n{program}"));
        path
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn desktop_driver_ends_when_its_spawning_thread_exits() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(dir.path(), "import time; time.sleep(20)");
        let root = dir.path().to_owned();
        let runtime = tokio::runtime::Handle::current();
        let mut child = std::thread::spawn(move || {
            let _guard = runtime.enter();
            spawn(&path, &root, false).unwrap()
        })
        .join()
        .unwrap();
        let status = timeout(Duration::from_secs(3), child.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(status.signal(), Some(nix::libc::SIGTERM));
    }

    #[tokio::test]
    async fn unanswered_request_expires_and_closes_admission() {
        let dir = tempfile::tempdir().unwrap();
        let path = fixture(
            dir.path(),
            "import sys, time\nsys.stdin.readline()\ntime.sleep(20)",
        );
        let mut child = spawn(&path, dir.path(), false).unwrap();
        let driver = Driver {
            pipes: Mutex::new(Pipes {
                input: child.stdin.take().unwrap(),
                output: BufReader::new(child.stdout.take().unwrap()).lines(),
            }),
            stop: CancellationToken::new(),
        };
        let request = json!({"method":"tools/call","id":1});
        let call = || driver.invoke("desktop", request.clone(), Duration::from_millis(100));
        let error = timeout(Duration::from_secs(3), call())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error, "uncertain");
        assert_eq!(call().await.unwrap_err(), "Desktop stopped");
        child.kill().await.unwrap();
    }

    #[tokio::test]
    async fn launched_programs_keep_the_persons_directories() {
        let dir = tempfile::tempdir().unwrap();
        let driver = fixture(
            dir.path(),
            r#"
import os, subprocess, sys
assert os.environ['CUA_DRIVER_RS_HOME'] == os.environ['CUA_DRIVER_TELEMETRY_HOME']
assert os.path.samefile(os.environ['CUA_DRIVER_RS_HOME'], os.path.dirname(__file__))
subprocess.run([sys.executable, '-c', '''
import json, os
assert os.path.samefile(".", os.path.expanduser("~"))
with open(os.path.join(os.environ["CUA_DRIVER_RS_HOME"], "paths"), "w") as f:
    json.dump([os.getenv(k) for k in ("HOME","USERPROFILE","LOCALAPPDATA","TMPDIR","TEMP","TMP")], f)
'''], check=True)
"#,
        );
        let mut child = spawn(&driver, dir.path(), false).unwrap();
        assert!(child.wait().await.unwrap().success());
        let paths: Vec<Option<String>> =
            serde_json::from_slice(&fs::read(dir.path().join("paths")).unwrap()).unwrap();
        let expected = [
            "HOME",
            "USERPROFILE",
            "LOCALAPPDATA",
            "TMPDIR",
            "TEMP",
            "TMP",
        ]
        .map(|k| std::env::var(k).ok());
        assert!(paths.as_slice() == expected.as_slice());
    }

    #[tokio::test]
    async fn cancellation_reaps_a_driver_that_never_answers_initialize() {
        let dir = tempfile::tempdir().unwrap();
        let driver = fixture(
            dir.path(),
            r#"
import os, sys, time
sys.stdin.readline()
with open(os.path.join(os.environ["CUA_DRIVER_RS_HOME"], "pid"), "w") as f:
    f.write(str(os.getpid()))
time.sleep(30)
"#,
        );
        let cancel = CancellationToken::new();
        let start = Session::start_cancellable(&driver, dir.path(), false, cancel.clone());
        let interrupt = async {
            loop {
                if let Ok(id) = fs::read_to_string(dir.path().join("pid"))
                    && let Ok(pid) = id.parse()
                {
                    cancel.cancel();
                    return Pid::from_raw(pid);
                }
                sleep(Duration::from_millis(5)).await;
            }
        };
        let (result, pid) = timeout(Duration::from_secs(3), async {
            tokio::join!(start, interrupt)
        })
        .await
        .unwrap();
        assert_eq!(result.err().unwrap().to_string(), "Desktop stopped");
        assert_eq!(getsid(Some(pid)), Err(Errno::ESRCH));
    }
}
