#[cfg(all(unix, test))]
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use fuigo_tty_utils::exited_unreaped;
use futures::{FutureExt as _, future::Shared};
#[cfg(unix)]
use nix::unistd::{Pid, getsid};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::{CancellationToken, DropGuard};

const GRACE: Duration = Duration::from_secs(1);
const IDLE: Duration = Duration::from_secs(30);
const STOPPED: &str = "Browser stopping, action outcome uncertain";

fn fields(name: &str) -> Option<&'static str> {
    Some(match name.strip_prefix("agent_browser_")? {
        "open" => "url",
        "tab_new" => "url label",
        "read" => "url requireMd llms outline filter readTimeoutMs",
        "snapshot" => "interactive compact depth selector includeUrls delta full",
        "click" => "selector button modifiers newTab human",
        "fill" => "selector text",
        "type" => "selector text clear delayMs",
        "press" => "key",
        "check" | "uncheck" | "get_text" => "selector",
        "select" => "selector values by",
        "scroll" => "direction amount selector",
        "wait_ms" => "ms",
        "wait_for_selector" => "selector state waitTimeoutMs",
        "wait_for_text" => "text waitTimeoutMs",
        "wait_for_load" => "state waitTimeoutMs",
        "screenshot" => "selector fullPage annotate format quality ifChanged threshold",
        "tab_switch" | "tab_close" => "tab",
        "get_url" | "get_title" | "close" | "back" | "forward" | "reload" | "tab_list" => "",
        _ => return None,
    })
}

/// The browser steps that can send, pay, publish or delete; the others only read, wait, move or fill in.
pub fn can_act(name: &str) -> bool {
    matches!(
        name.strip_prefix("agent_browser_").unwrap_or(name),
        "open" | "reload" | "tab_new" | "click" | "type" | "press" | "select" | "check" | "uncheck"
    )
}

pub fn expose(mut tool: Value, consequence: &Value) -> Option<Value> {
    let act = can_act(tool["name"].as_str()?);
    let allowed = fields(tool["name"].as_str()?)?;
    tool["description"].as_str()?;
    let schema = tool.get_mut("inputSchema")?;
    let props = schema.get_mut("properties")?.as_object_mut()?;
    props.retain(|key, _| {
        matches!(key.as_str(), "observe" | "timeoutMs")
            || allowed.split_whitespace().any(|k| k == key.as_str())
    });
    if act {
        crate::desktop::add_consequence(schema, consequence.clone()).ok()?;
    }
    schema["additionalProperties"] = json!(false);
    Some(tool)
}

type Request = (Value, oneshot::Sender<Value>);
type Live = Mutex<Option<Session>>;

pub struct Web {
    pub instructions: String,
    tools: Vec<Value>,
    stop: CancellationToken,
    _on_drop: DropGuard,
    tx: mpsc::Sender<Request>,
    live: Weak<Live>,
    done: Shared<oneshot::Receiver<Result<(), String>>>,
}

impl Web {
    pub async fn start(
        driver: &Path,
        chrome: &Path,
        field: Value,
        stop: CancellationToken,
    ) -> Result<Self> {
        let stop = stop.child_token();
        let (tx, rx) = mpsc::channel(1);
        let (task, owner) =
            crate::install::retry_spawn(&stop, STOPPED, || Session::spawn(driver, chrome)).await?;
        let running = Arc::new(Mutex::new(None));
        let live = Arc::downgrade(&running);
        let (finish, done) = oneshot::channel();
        let cancel = stop.clone();
        tokio::spawn(async move {
            let result = task.run(rx, cancel, running, owner).await;
            let _ = finish.send(result.map_err(|e| e.to_string()));
        });
        let mut web = Self {
            instructions: String::new(),
            tools: Vec::new(),
            _on_drop: stop.clone().drop_guard(),
            stop,
            tx,
            live,
            done: done.shared(),
        };
        let startup = timeout(GRACE * 30, web.discover(driver, field)).await;
        if let Err(e) = startup.context("Browser startup timed out").and_then(|r| r) {
            web.close().await?;
            return Err(e);
        }
        Ok(web)
    }

    async fn discover(&mut self, driver: &Path, field: Value) -> Result<()> {
        let init = self
            .request(
                "initialize",
                json!({
                    "protocolVersion":"2025-11-25", "capabilities":{},
                    "clientInfo":{"name":"fuigo", "version":env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        ensure!(
            init["serverInfo"]["version"]
                .as_str()
                .is_some_and(|v| crate::install::browser_version_matches(driver, v)),
            "Unsupported agent-browser version"
        );
        self.instructions = init["instructions"].as_str().unwrap_or_default().into();
        let mut list = self.request("tools/list", json!({})).await?;
        let tools = list
            .get_mut("tools")
            .and_then(Value::as_array_mut)
            .context("Missing browser tools")?;
        self.tools = tools
            .drain(..)
            .filter_map(|tool| expose(tool, &field))
            .collect();
        ensure!(!self.tools.is_empty(), "Missing browser tools");
        Ok(())
    }

    pub fn tools(&self) -> &[Value] {
        &self.tools
    }

    pub fn is_stopped(&self) -> bool {
        self.stop.is_cancelled()
    }

    pub fn alive(&self) -> bool {
        !self.is_stopped() && self.live.upgrade().is_some_and(|s| Session::alive(&s))
    }

    pub async fn call<F: Future<Output = Result<()>>>(
        &self,
        name: &str,
        mut args: Value,
        decide: impl FnOnce(String) -> F,
    ) -> Result<Value> {
        ensure!(self.alive(), STOPPED);
        let tool = self
            .tools
            .iter()
            .find(|t| t["name"] == name)
            .context("Unknown browser tool")?;
        let params = args.as_object_mut().context("Expected browser arguments")?;
        let consequence = match params.remove("consequence") {
            None if !can_act(name) => json!("none"),
            given => given.context("Missing consequence")?,
        };
        let words = consequence
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .context("Invalid consequence")?;
        for (key, value) in params {
            ensure!(
                tool["inputSchema"]["properties"]
                    .get(key.as_str())
                    .is_some(),
                "Unsupported browser argument"
            );
            // Several wait and read arguments are parsed as options even in value position.
            if let Some(s) = value.as_str() {
                let literal = match key.as_str() {
                    "text" => matches!(name, "agent_browser_fill" | "agent_browser_type"),
                    "selector" => matches!(
                        name,
                        "agent_browser_click"
                            | "agent_browser_check"
                            | "agent_browser_uncheck"
                            | "agent_browser_select"
                            | "agent_browser_screenshot"
                    ),
                    "key" => true,
                    _ => false,
                };
                ensure!(literal || !s.starts_with('-'), "Unexpected browser option");
                if key == "tab" && name == "agent_browser_tab_switch" {
                    ensure!(
                        !matches!(s, "new" | "list" | "close" | "keep"),
                        "Use a tab ID for this label"
                    );
                }
                if key == "url" {
                    let url = s.trim().to_ascii_lowercase();
                    if url == "about:blank"
                        || url.starts_with("https://")
                        || url.starts_with("http://")
                    {
                        continue;
                    }
                    let host = url.split(['/', '?', '#']).next().unwrap_or_default();
                    ensure!(
                        !host.contains(':')
                            || host == "[::1]"
                            || host
                                .strip_prefix("localhost:")
                                .is_some_and(|port| port.parse::<u16>().is_ok())
                            || host
                                .parse::<std::net::SocketAddr>()
                                .is_ok_and(|addr| addr.ip().is_loopback()),
                        "Expected a web URL"
                    );
                    // Only tab new omits the driver's HTTPS default for bare hosts.
                    if name == "agent_browser_tab_new" && !url.is_empty() {
                        *value = json!(format!("https://{}", s.trim()));
                    }
                }
            }
        }
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => bail!(STOPPED),
            result = async { decide(words.to_owned()).await } => result?,
        }
        // A lone screenshot selector can be interpreted as a destination by the CLI.
        if name == "agent_browser_screenshot" && args.get("selector").is_some() {
            args["path"] = if args["format"] == "jpeg" {
                json!("./capture.jpg")
            } else {
                json!("./capture.png")
            };
        }
        let call = self.request("tools/call", json!({"name":name, "arguments":args}));
        if name == "agent_browser_close" {
            let result = timeout(GRACE, call).await;
            self.close().await?;
            return result.context(STOPPED)?;
        }
        let result = call.await;
        if result.is_err() {
            self.close().await.context(STOPPED)?;
        }
        result
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value> {
        let (reply, result) = oneshot::channel();
        let message = json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params});
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => bail!(STOPPED),
            result = async {
                self.tx.send((message, reply)).await.map_err(|_| anyhow::anyhow!(STOPPED))?;
                result.await.context(STOPPED)
            } => result,
        }
    }

    pub fn stop(&self) {
        self.stop.cancel();
    }

    pub async fn close(&self) -> Result<()> {
        self.stop();
        self.done
            .clone()
            .await
            .context("Browser exit unconfirmed")?
            .map_err(anyhow::Error::msg)
    }
}

struct Session {
    dir: tempfile::TempDir,
    daemon: Child,
    mcp: Child,
    children: Children,
    #[cfg(target_os = "macos")]
    watch: Option<std::io::PipeWriter>,
}

impl Session {
    #[allow(
        clippy::disallowed_methods,
        reason = "Children tracks both programs and shutdown ends and checks them"
    )]
    fn spawn(driver: &Path, chrome: &Path) -> Result<(Self, std::fs::File)> {
        ensure!(
            driver.is_absolute() && chrome.is_absolute(),
            "Expected absolute browser paths"
        );
        let (owner, dir) = crate::lock::scratch()?;
        let root = dir.path();
        ensure!(
            root.to_str().is_some() && chrome.to_str().is_some(),
            "Invalid browser path"
        );
        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .context("Invalid session name")?;
        let session = root.join(name);
        // The CLI replaces even a live daemon if its launch configuration is missing.
        std::fs::write(session.with_extension("config"), br#"{"debug":false}"#)?;
        std::fs::write(root.join("config.json"), "{}")?;
        std::fs::create_dir(root.join("downloads"))?;
        // Chrome on Windows never finishes starting when USERPROFILE has no AppData\Local.
        #[cfg(windows)]
        std::fs::create_dir_all(root.join("AppData/Local"))?;
        let mut cmd = Command::new(driver);
        fuigo_tty_utils::detach_command(&mut cmd);
        fuigo_tty_utils::kill_on_parent_death_std(cmd.as_std_mut());
        #[cfg(target_os = "macos")]
        let watch = Some(watch_owner(&mut cmd, &owner)?);
        #[cfg(windows)]
        let children = Children::new()?;
        #[cfg(windows)]
        let spawn = |cmd: &mut Command| children.spawn(cmd);
        #[cfg(unix)]
        let spawn = |cmd: &mut Command| -> Result<Child> { Ok(cmd.spawn()?) };
        cmd.kill_on_drop(true).current_dir(root).env_clear();
        for key in ["PATH", "SystemRoot", "WINDIR", "LANG"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "TEMP",
            "TMP",
            "TMPDIR",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SCREENSHOT_DIR",
        ] {
            cmd.env(key, root);
        }
        cmd.env("AGENT_BROWSER_CONFIG", root.join("config.json"))
            .env("AGENT_BROWSER_SESSION", name)
            .env("AGENT_BROWSER_PROFILE", root.join("profile"))
            .env("AGENT_BROWSER_DOWNLOAD_PATH", root.join("downloads"))
            .env("AGENT_BROWSER_EXECUTABLE_PATH", chrome)
            .env("AGENT_BROWSER_FLOWS_DIR", root.join("flows"))
            .envs(crate::install::browser_env())
            .env(
                "AGENT_BROWSER_IDLE_TIMEOUT_MS",
                IDLE.as_millis().to_string(),
            )
            .env("AGENT_BROWSER_NO_WEBMCP", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let daemon = spawn(cmd.env("AGENT_BROWSER_DAEMON", "1"))?;
        // A capped CLI cannot admit a detached replacement if our daemon dies.
        std::fs::create_dir(root.join(".admission.lock"))?;
        let mcp = spawn(
            cmd.env_remove("AGENT_BROWSER_DAEMON")
                .env("AGENT_BROWSER_MAX_SESSIONS", "1")
                .args(["mcp", "--tools", "core", "--no-webmcp"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
        )?;
        #[cfg(unix)]
        let children = Children::track([&daemon, &mcp])?;
        Ok((
            Self {
                dir,
                daemon,
                mcp,
                children,
                #[cfg(target_os = "macos")]
                watch,
            },
            owner,
        ))
    }

    fn alive(live: &Live) -> bool {
        live.lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| !exited_unreaped(&s.daemon) && !exited_unreaped(&s.mcp))
    }

    async fn run(
        mut self,
        mut rx: mpsc::Receiver<Request>,
        stop: CancellationToken,
        live: Arc<Live>,
        owner: std::fs::File,
    ) -> Result<()> {
        let root = self.dir.path().to_owned();
        let name = root
            .file_name()
            .and_then(|n| n.to_str())
            .context("Missing session")?;
        let session = root.join(name);
        let pid = self.daemon.id().context("Missing browser daemon")?;
        let mut input = self.mcp.stdin.take().context("Missing browser input")?;
        let mut output =
            BufReader::new(self.mcp.stdout.take().context("Missing browser output")?).lines();
        *live.lock().unwrap() = Some(self);
        let mut control = None;
        let mut verified = false;
        let serve = async {
            while control.is_none() {
                if !Self::alive(&live) {
                    return None;
                }
                #[cfg(unix)]
                {
                    control = tokio::net::UnixStream::connect(session.with_extension("sock"))
                        .await
                        .ok();
                }
                #[cfg(windows)]
                if let Some(port) = std::fs::read_to_string(session.with_extension("port"))
                    .ok()
                    .and_then(|s| s.trim().parse::<u16>().ok())
                {
                    control = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                        .await
                        .ok();
                }
                if control.is_none() {
                    sleep(Duration::from_millis(10)).await;
                }
            }
            let stream = control.as_mut()?;
            loop {
                // Refresh the driver's idle timer only while Fuigo is listening.
                let request = if verified {
                    timeout(IDLE / 3, rx.recv()).await.ok()
                } else {
                    None
                };
                let Some(request) = request else {
                    stream
                        .write_all(b"{\"id\":\"owner\",\"action\":\"session_info\"}\n")
                        .await
                        .ok()?;
                    let line = BufReader::new(&mut *stream)
                        .lines()
                        .next_line()
                        .await
                        .ok()??;
                    let info: Value = serde_json::from_str(&line).ok()?;
                    verified =
                        info["data"]["session"] == name && info["data"]["backgroundPid"] == pid;
                    if !verified {
                        break;
                    }
                    continue;
                };
                let (msg, reply) = request?;
                if reply.is_closed() {
                    continue;
                }
                if stop.is_cancelled() || !Self::alive(&live) {
                    break;
                }
                if msg["method"] == "tools/list" {
                    input
                        .write_all(
                            b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
                        )
                        .await
                        .ok()?;
                }
                input.write_all(format!("{msg}\n").as_bytes()).await.ok()?;
                let line = output.next_line().await.ok()??;
                let mut answer: Value = serde_json::from_str(&line).ok()?;
                if answer["id"] != 1 {
                    break;
                }
                if answer.get("error").is_some() {
                    let _ = reply.send(json!({"isError":true, "content":[{"type":"text","text":"Invalid browser request"}]}));
                    continue;
                }
                let result = answer.get_mut("result")?.take();
                // A timed-out CLI has no exit code, but its daemon can still be typing.
                if result
                    .pointer("/structuredContent/exitCode")
                    .is_some_and(Value::is_null)
                {
                    break;
                }
                // A correction can drop the waiter while this command finishes.
                let _ = reply.send(result);
            }
            Some(())
        };
        tokio::select! {
            biased;
            _ = stop.cancelled() => (),
            _ = serve => (),
        }
        stop.cancel();
        drop(rx);
        drop(input);
        drop(output);
        if let Some(mut stream) = control
            && verified
        {
            let _ = timeout(
                GRACE,
                stream.write_all(b"{\"id\":\"end\",\"action\":\"close\"}\n"),
            )
            .await;
        }
        self = live.lock().unwrap().take().unwrap();
        let exit = timeout(GRACE * 3, self.shutdown()).await;
        drop((self.daemon, self.mcp, self.children, owner));
        let files = tokio::task::spawn_blocking(move || self.dir.close());
        // Files that are still busy are removed the next time the drivers are checked.
        let _ = timeout(GRACE, files).await;
        exit.context("Browser processes may still be running, action outcome uncertain")?
    }

    async fn shutdown(&mut self) -> Result<()> {
        let deadline = Instant::now() + GRACE;
        let mut forced = false;
        loop {
            // Keep both leaders unreaped so neither private session ID can be recycled.
            let exited = exited_unreaped(&self.daemon) && exited_unreaped(&self.mcp);
            let force = Instant::now() >= deadline;
            #[cfg(target_os = "macos")]
            if exited && let Some(mut watch) = self.watch.take() {
                use std::io::Write as _;
                let _ = watch.write_all(b"xx");
            }
            if exited || force {
                let empty = self.children.sweep(force).await?;
                if exited && empty {
                    break;
                }
            }
            // Give the driver one poll to reap its children before forcing it down too.
            if forced && !exited {
                for child in [&mut self.daemon, &mut self.mcp] {
                    if !exited_unreaped(child) {
                        let _ = child.start_kill();
                    }
                }
            }
            forced = force;
            sleep(Duration::from_millis(30)).await;
        }
        let (daemon, server) = tokio::join!(self.daemon.wait(), self.mcp.wait());
        // All processes are gone. The caller knows whether a step was still running.
        if forced {
            return Ok(());
        }
        ensure!(
            daemon?.success() && server?.success(),
            "Browser process failed, action outcome uncertain"
        );
        Ok(())
    }
}

#[cfg(unix)]
struct Children([u32; 2]);

#[cfg(unix)]
impl Children {
    fn track(children: [&Child; 2]) -> Result<Self> {
        let ids = children.map(|c| c.id().unwrap_or_default());
        for id in ids {
            let pid = Pid::from_raw(id as i32);
            ensure!(
                pid.as_raw() > 1 && getsid(Some(pid))? == pid,
                "Browser session not isolated"
            );
        }
        Ok(Self(ids))
    }

    fn owns(&self, pid: Pid) -> Result<bool> {
        if pid.as_raw() <= 1 || self.0.contains(&(pid.as_raw() as u32)) {
            return Ok(false);
        }
        // Chrome changes process group, but only descendants inherit these sessions.
        match getsid(Some(pid)) {
            Ok(sid) => Ok(self.0.contains(&(sid.as_raw() as u32))),
            Err(nix::errno::Errno::ESRCH) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn sweep(&self, force: bool) -> Result<bool> {
        let out = Command::new("/bin/ps")
            .env_clear()
            .args(["-A", "-o", "pid="])
            .kill_on_drop(true)
            .output()
            .await?;
        ensure!(
            out.status.success() && !out.stdout.is_empty(),
            "Browser process check failed"
        );
        let mut empty = true;
        for id in std::str::from_utf8(&out.stdout)?.split_whitespace() {
            let pid = Pid::from_raw(id.parse()?);
            if self.owns(pid)? {
                empty = false;
                if force {
                    self.terminate(pid)?;
                }
            }
        }
        Ok(empty)
    }

    #[cfg(target_os = "linux")]
    fn terminate(&self, pid: Pid) -> Result<()> {
        use nix::libc;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        // SAFETY: pidfd_open takes only values and returns a fresh descriptor on success.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid.as_raw(), 0u32) };
        if fd < 0 {
            return signal_result();
        }
        // SAFETY: this is the only owner of the newly opened descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        if self.owns(pid)? {
            // SAFETY: the handle pins the process across the ownership check and signal.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    fd.as_raw_fd(),
                    libc::SIGKILL,
                    std::ptr::null::<libc::siginfo_t>(),
                    0u32,
                )
            };
            if rc < 0 {
                return signal_result();
            }
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn terminate(&self, pid: Pid) -> Result<()> {
        use nix::sys::signal::{Signal, kill};
        #[cfg(target_os = "macos")]
        let Some(start) = started(pid) else {
            return Ok(());
        };
        if self.owns(pid)? {
            #[cfg(target_os = "macos")]
            if started(pid) != Some(start) {
                return Ok(());
            }
            match kill(pid, Signal::SIGKILL) {
                Ok(()) | Err(nix::errno::Errno::ESRCH) => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

// A watcher in each private session pins its ID even after the leader exits.
#[cfg(target_os = "macos")]
fn watch_owner(cmd: &mut Command, owner: &std::fs::File) -> std::io::Result<std::io::PipeWriter> {
    use nix::libc;
    use std::os::fd::AsRawFd as _;
    let (reader, writer) = std::io::pipe()?;
    let lease = owner.as_raw_fd();
    let mut pids = vec![0i32; 100_000];
    // SAFETY: The watcher uses preallocated buffers and raw system calls, then exits without unwinding.
    unsafe {
        let limit = libc::sysconf(libc::_SC_OPEN_MAX);
        if limit <= 0 {
            return Err(std::io::Error::last_os_error());
        }
        // An unlimited limit does not fit the descriptor type.
        let limit = limit.min(1 << 20) as i32;
        cmd.pre_exec(move || {
            let sid = libc::getpid();
            if sid <= 1 || libc::getsid(0) != sid {
                return Err(std::io::Error::from_raw_os_error(libc::EPERM));
            }
            match libc::fork() {
                -1 => return Err(std::io::Error::last_os_error()),
                0 => (),
                _ => return Ok(()),
            }
            let pipe = reader.as_raw_fd();
            for fd in 0..limit {
                if fd != pipe && fd != lease {
                    libc::close(fd);
                }
            }
            let mut byte = 0u8;
            loop {
                match libc::read(pipe, (&raw mut byte).cast(), 1) {
                    1 => libc::_exit(0),
                    -1 if *libc::__error() == libc::EINTR => continue,
                    _ => break,
                }
            }
            // Stop the launcher before sweeping Chrome's separate process groups.
            if libc::getsid(sid) == sid {
                libc::kill(sid, libc::SIGKILL);
            }
            let me = libc::getpid();
            for _ in 0..3 {
                let count = libc::proc_listallpids(
                    pids.as_mut_ptr().cast(),
                    std::mem::size_of_val(pids.as_slice()) as i32,
                );
                for &pid in pids.iter().take(count.max(0) as usize) {
                    if pid > 1
                        && pid != me
                        && libc::getsid(pid) == sid
                        && let Some(start) = started(Pid::from_raw(pid))
                        && libc::getsid(pid) == sid
                        && started(Pid::from_raw(pid)) == Some(start)
                    {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
            libc::_exit(0);
        });
    }
    Ok(writer)
}

#[cfg(target_os = "macos")]
fn started(pid: Pid) -> Option<(u64, u64)> {
    use nix::libc;
    // SAFETY: proc_pidinfo fills the integer fields of the supplied BSD info buffer.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of_val(&info) as i32;
        let got = libc::proc_pidinfo(
            pid.as_raw(),
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast(),
            size,
        );
        (got == size).then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }
}

#[cfg(target_os = "linux")]
fn signal_result() -> Result<()> {
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() == Some(nix::libc::ESRCH) {
        Ok(())
    } else {
        Err(error.into())
    }
}

#[cfg(windows)]
struct Children(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Children {
    fn new() -> Result<Self> {
        use std::os::windows::io::FromRawHandle as _;
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: The fresh job and its limits buffer live through the call.
        unsafe {
            let job = CreateJobObjectW(None, windows::core::PCWSTR::null())?;
            let owned = Self(std::os::windows::io::OwnedHandle::from_raw_handle(job.0));
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            )?;
            Ok(owned)
        }
    }

    fn assign(&self, child: &Child) -> Result<()> {
        use std::os::windows::io::AsRawHandle as _;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;

        // SAFETY: Both borrowed handles remain live until assignment completes.
        unsafe {
            AssignProcessToJobObject(
                HANDLE(self.0.as_raw_handle()),
                HANDLE(child.raw_handle().context("Browser exited")?),
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn track(children: [&Child; 2]) -> Result<Self> {
        let job = Self::new()?;
        for child in children {
            job.assign(child)?;
        }
        Ok(job)
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "Windows owns the child until job assignment"
    )]
    fn held(cmd: &mut Command) -> std::io::Result<Child> {
        use windows::Win32::System::Threading::{CREATE_NO_WINDOW, DEBUG_ONLY_THIS_PROCESS};
        // Windows holds the initial debug event and kills the child on owner death until detach.
        cmd.creation_flags((CREATE_NO_WINDOW | DEBUG_ONLY_THIS_PROCESS).0)
            .spawn()
    }

    fn spawn(&self, cmd: &mut Command) -> Result<Child> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn DebugActiveProcessStop(pid: u32) -> i32;
        }

        let mut child = Self::held(cmd)?;
        let pid = child.id().context("Browser exited")?;
        let assigned = self.assign(&child);
        if assigned.is_err() {
            let _ = child.start_kill();
        }
        // SAFETY: Only detach our newly created child, on the thread that started it.
        if unsafe { DebugActiveProcessStop(pid) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        assigned?;
        Ok(child)
    }

    async fn sweep(&self, force: bool) -> Result<bool> {
        use std::os::windows::io::AsRawHandle as _;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject, TerminateJobObject,
        };
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: The output buffer matches the job information class and the job is borrowed.
        unsafe {
            let job = HANDLE(self.0.as_raw_handle());
            QueryInformationJobObject(
                Some(job),
                JobObjectBasicAccountingInformation,
                std::ptr::from_mut(&mut info).cast(),
                std::mem::size_of_val(&info) as u32,
                None,
            )?;
            if force && info.ActiveProcesses != 0 {
                TerminateJobObject(job, 1)?;
            }
        }
        Ok(info.ActiveProcesses == 0)
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, windows))]
#[tokio::test]
async fn assigned_browser_can_run_after_handoff() {
    let job = Children::new().unwrap();
    let mut child = job
        .spawn(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "web::tests::job::blocked_driver"])
                .env_remove("SCREEN_TEST_BLOCK")
                .kill_on_drop(true),
        )
        .unwrap();
    assert!(
        timeout(GRACE * 5, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
}

#[cfg(all(test, any(windows, target_os = "macos")))]
#[tokio::test]
async fn driver_cannot_outlive_a_crashed_owner() {
    const CASE: &str = "FUIGO_BROWSER_CRASH_TEST";
    let exe = std::env::current_exe().unwrap();
    if let Some(path) = std::env::var_os(CASE) {
        let root = Path::new(&path);
        #[cfg(windows)]
        {
            let child = Children::held(
                Command::new(exe)
                    .args(["--exact", "web::tests::job::blocked_driver"])
                    .env("SCREEN_TEST_BLOCK", "1")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null()),
            )
            .unwrap();
            std::fs::write(
                root.join("launching.daemon"),
                child.id().unwrap().to_string(),
            )
            .unwrap();
            std::process::exit(42);
        }
        #[cfg(target_os = "macos")]
        {
            let driver = root.join("driver");
            crate::write_program(&driver, include_str!("web/fixture.py"));
            let web = Web::start(
                &driver,
                &root.join("launching"),
                json!({"type":"string"}),
                CancellationToken::new(),
            )
            .await
            .unwrap();
            let call = web.call(
                "agent_browser_open",
                json!({"consequence":"none"}),
                |_| async { Ok(()) },
            );
            tokio::select! {
                _ = call => panic!("call returned before the owner left"),
                _ = sleep(GRACE * 5) => panic!("missing browser helpers"),
                _ = async {
                    while !root.join("launching.cli").exists() || !root.join("launching.browser").exists() {
                        sleep(Duration::from_millis(10)).await;
                    }
                } => std::process::exit(42),
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let status = Command::new(exe)
        .args(["--exact", "web::driver_cannot_outlive_a_crashed_owner"])
        .env(CASE, dir.path())
        .status()
        .await
        .unwrap();
    assert_eq!(status.code(), Some(42));
    #[cfg(windows)]
    let suffixes = ["daemon"];
    #[cfg(target_os = "macos")]
    let suffixes = ["daemon", "server", "browser", "cli"];
    timeout(GRACE * 5, async {
        for suffix in suffixes {
            let pid =
                std::fs::read_to_string(dir.path().join(format!("launching.{suffix}"))).unwrap();
            let pid = pid.parse().unwrap();
            while fuigo_shell_base::util::is_process_alive(pid) {
                sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await
    .unwrap();
    #[cfg(target_os = "macos")]
    crate::lock::cleanup_scratch();
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn timed_out_typing_closes_the_session_before_reporting_uncertainty() {
    let dir = tempfile::tempdir().unwrap();
    let driver = dir.path().join("driver");
    let fixture = include_str!("web/fixture.py")
        .replace("open fill ", "open type ")
        .replace(
            "'arguments':args",
            "'isError':'timeoutMs' in args, 'structuredContent':{\
             'exitCode':None if 'timeoutMs' in args else 0}, 'arguments':args",
        );
    std::fs::write(&driver, fixture).unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o700)).unwrap();
    let task = CancellationToken::new();
    let chrome = dir.path().join("typing");
    let start = || Web::start(&driver, &chrome, json!({"type":"string"}), task.clone());
    let web = start().await.unwrap();
    let args = json!({"selector":"@e1","text":"abc","timeoutMs":1,"consequence":"none"});
    let error = web
        .call("agent_browser_type", args, |_| async { Ok(()) })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("uncertain"));
    assert!(dir.path().join("typing.close").exists());
    assert!(web.is_stopped() && !web.alive());
    web.close().await.unwrap();
    let old = std::fs::read(dir.path().join("typing.root")).unwrap();
    let next = start().await.unwrap();
    assert_ne!(old, std::fs::read(dir.path().join("typing.root")).unwrap());
    next.call(
        "agent_browser_get_url",
        json!({"consequence":"none"}),
        |_| async { Ok(()) },
    )
    .await
    .unwrap();
    next.close().await.unwrap();
}
