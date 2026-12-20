//! Starts a snapshot's git in its own session through `posix_spawn` (R-432).
//!
//! `fuigo_tty_utils::detach_std_command` asks for the new session in a `pre_exec` hook, which makes std use `fork`. A fork
//! copies the page tables of the whole process and holds the allocator's locks meanwhile, and every turn starts several
//! gits. `POSIX_SPAWN_SETSID` gives the same protection without a fork: a process in a session without a terminal, and
//! all it starts, cannot open `/dev/tty`, so nothing can prompt on, read from or be stopped by the user's terminal.

use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStringExt as _;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{ExitStatus, Output};

use nix::spawn::{PosixSpawnAttr, PosixSpawnFileActions, PosixSpawnFlags, posix_spawnp};
use nix::sys::signal::{SigSet, Signal, kill};
use nix::unistd::{Pid, getsid};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::unix::pipe;
use tokio::signal::unix::{Signal as SignalStream, SignalKind, signal};

/// `POSIX_SPAWN_SETSID`; the `libc` crate has no Apple value (`<spawn.h>`, macOS 10.15).
#[cfg(target_vendor = "apple")]
const SETSID: libc::c_int = 0x0400;
#[cfg(not(target_vendor = "apple"))]
const SETSID: libc::c_int = libc::POSIX_SPAWN_SETSID as libc::c_int;

/// A running git. Dropped before it was waited for, it is killed and reaped.
pub(super) struct Child {
    pid: Option<Pid>,
    exits: SignalStream,
    pub(super) stdin: Option<pipe::Sender>,
    stdout: pipe::Receiver,
    stderr: pipe::Receiver,
}

fn cstring(text: impl Into<OsString>) -> io::Result<CString> {
    Ok(CString::new(text.into().into_vec())?)
}

/// Start `cmd` (its program, arguments, folder and environment; its stdio and hooks are not read) in a new session,
/// with piped output, and with piped input when `input`. An error means no git runs (one that started without a
/// confirmed session of its own was killed and reaped): the caller then takes the `fork` path, which has the same
/// protection.
pub(super) fn spawn(cmd: &std::process::Command, input: bool) -> io::Result<Child> {
    if std::env::var_os(fuigo_tty_utils::RESET_CHILD_OOM_ENV).is_some() {
        return Err(io::ErrorKind::Unsupported.into()); // only the hook can reset the child's OOM score
    }
    let program = cstring(cmd.get_program())?;
    let mut args = vec![program.clone()];
    if let Some(dir) = cmd.get_current_dir() {
        // git changes folder itself: `addchdir_np` is missing from older libcs. A wrapper named git on PATH therefore
        // starts in Fuigo's own folder, not in the repository.
        args.extend([cstring("-C")?, cstring(dir)?]);
    }
    for arg in cmd.get_args() {
        args.push(cstring(arg)?);
    }
    let mut env: std::collections::BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (name, value) in cmd.get_envs() {
        match value {
            Some(value) => env.insert(name.into(), value.into()),
            None => env.remove(name),
        };
    }
    let env = env
        .into_iter()
        .map(|(mut pair, value)| {
            pair.push("=");
            pair.push(value);
            cstring(pair)
        })
        .collect::<io::Result<Vec<_>>>()?;

    // Listening before the child exists: its exit cannot be missed.
    let exits = signal(SignalKind::child())?;
    let (child_in, stdin): (OwnedFd, _) = if input {
        let (read, write) = io::pipe()?;
        let write = pipe::Sender::from_owned_fd(write.into())?;
        (read.into(), Some(write))
    } else {
        (std::fs::File::open("/dev/null")?.into(), None)
    };
    let (stdout, child_out) = io::pipe()?;
    let (stderr, child_err) = io::pipe()?;
    let stdout = pipe::Receiver::from_owned_fd(stdout.into())?;
    let stderr = pipe::Receiver::from_owned_fd(stderr.into())?;

    let mut files = PosixSpawnFileActions::init()?;
    files.add_dup2(child_in.as_raw_fd(), 0)?;
    files.add_dup2(child_out.as_raw_fd(), 1)?;
    files.add_dup2(child_err.as_raw_fd(), 2)?;
    // Signals as std sets them for a child: the mask is inherited, SIGPIPE is at its default.
    let mut attr = PosixSpawnAttr::init()?;
    attr.set_sigdefault(&SigSet::from(Signal::SIGPIPE))?;
    attr.set_flags(
        PosixSpawnFlags::POSIX_SPAWN_SETSIGDEF | PosixSpawnFlags::from_bits_retain(SETSID),
    )?;
    let pid = posix_spawnp(&program, &files, &attr, &args, &env)?;
    // A system that ignores the flag must not leave git on the user's terminal. No answer counts the same (a system may
    // give none for a git that has ended already): git is reaped here, so two never run at once.
    if session_of(pid) != Ok(pid) {
        let _ = kill(pid, Signal::SIGKILL);
        let _ = reap(pid, 0);
        return Err(io::ErrorKind::Unsupported.into());
    }
    Ok(Child {
        pid: Some(pid),
        exits,
        stdin,
        stdout,
        stderr,
    })
}

#[cfg(test)]
type SessionAnswer = Box<dyn FnOnce(Pid) -> nix::Result<Pid>>;

#[cfg(test)]
thread_local! {
    /// Answers the next session check on this thread.
    pub(super) static SESSION_ANSWER: std::cell::Cell<Option<SessionAnswer>> = const { std::cell::Cell::new(None) };
    /// The last git reaped by this thread.
    pub(super) static REAPED_HERE: std::cell::Cell<Option<Pid>> = const { std::cell::Cell::new(None) };
}

fn session_of(pid: Pid) -> nix::Result<Pid> {
    #[cfg(test)]
    if let Some(answer) = SESSION_ANSWER.take() {
        return answer(pid);
    }
    getsid(Some(pid))
}

impl Child {
    #[cfg(test)]
    pub(super) fn pid(&self) -> Pid {
        self.pid.expect("not waited for yet")
    }

    /// Feed `input`, read all output and wait for the exit. A failed feed is returned beside the output, as
    /// the caller judges both.
    pub(super) async fn output(
        mut self,
        input: Option<Vec<u8>>,
    ) -> io::Result<(Output, io::Result<()>)> {
        let stdin = self.stdin.take();
        let feed = async move {
            match (stdin, input) {
                (Some(mut stdin), Some(bytes)) => stdin.write_all(&bytes).await,
                _ => Ok(()),
            }
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let (fed, out, err) = tokio::join!(
            feed,
            self.stdout.read_to_end(&mut stdout),
            self.stderr.read_to_end(&mut stderr),
        );
        out?;
        err?;
        let status = self.wait().await?;
        let output = Output {
            status,
            stdout,
            stderr,
        };
        Ok((output, fed))
    }

    async fn wait(&mut self) -> io::Result<ExitStatus> {
        let Some(pid) = self.pid else {
            return Err(io::ErrorKind::InvalidInput.into());
        };
        loop {
            let reaped = reap(pid, libc::WNOHANG);
            if !matches!(reaped, Ok(None)) {
                self.pid = None;
            }
            if let Some(status) = reaped? {
                return Ok(status);
            }
            if self.exits.recv().await.is_none() {
                // The caller holds the snapshot state: fail the pass, do not spin.
                return Err(io::Error::other("no more signals from the runtime"));
            }
        }
    }
}

/// `waitpid`; `None` while the child still runs (`WNOHANG`).
fn reap(pid: Pid, flags: libc::c_int) -> io::Result<Option<ExitStatus>> {
    let mut status = 0;
    loop {
        // SAFETY: `status` outlives the call; `pid` is this process's own child, not yet reaped.
        match unsafe { libc::waitpid(pid.as_raw(), &mut status, flags) } {
            0 => return Ok(None),
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => {
                #[cfg(test)]
                REAPED_HERE.set(Some(pid));
                return Ok(Some(ExitStatus::from_raw(status)));
            }
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let Some(pid) = self.pid.take() else { return };
        let _ = kill(pid, Signal::SIGKILL);
        // Off this thread: a killed process can take a moment to go.
        let reaper = std::thread::Builder::new()
            .name("git-reap".into())
            .spawn(move || reap(pid, 0));
        if reaper.is_err() {
            let _ = reap(pid, 0);
        }
    }
}
