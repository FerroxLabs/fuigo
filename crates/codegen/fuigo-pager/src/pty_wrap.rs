//! Local PTY wrapper: the engine behind `fuigo wrap` (see [`crate::wrap_cmd`]).
//!
//! Spawns a command inside a local pseudo-terminal and pipes its output through `crate::wrap_filter::Osc52Filter`.
//! The filter intercepts OSC 52 clipboard sequences, making "copy" work for programs that cannot reach the user's clipboard (containers, SSH).
//! Copy works even under terminals without OSC 52 support.
//! The filter also answers the private host clipboard image request OSC (see [`crate::wrap_clipboard_image`]).
//! It reports DEC private mode changes to `crate::wrap_restore::ModeTracker`.
//!
//! This module owns the PTY setup, the writer/stdin/resize threads, and the exit paths.
//! The exit paths (drop guard, termination-signal thread) restore the outer terminal when the child dies with modes still latched.

use anyhow::Result;
use std::io::{Read, Write};
use std::sync::Arc;

use crate::theme::system_appearance::SystemAppearance;
use crate::wrap_filter::Osc52Filter;
use crate::wrap_restore::ModeTracker;

/// Queued PTY-input chunks before senders block (stdin) or drop (host-image frames); bounds memory.
const WRITE_QUEUE_BOUND: usize = 64;

/// Sets the OSC 52 sink markers and, when known, the local appearance (`LC_*` survives SSH).
fn apply_wrap_child_env(
    cmd: &mut portable_pty::CommandBuilder,
    appearance: Option<SystemAppearance>,
) {
    // The wrapped program is the user's own: it never sees Fuigo's secrets (P120).
    // Read from the builder's own base environment, not only this process's: on Windows `CommandBuilder::new` also
    // loads the system and user registry environment, which can hold a secret this process does not. This process's
    // names too, for a value that is not UTF-8 (`iter_full_env_as_str` skips it).
    let mut secrets: Vec<std::ffi::OsString> = cmd
        .iter_full_env_as_str()
        .map(|(name, _)| name)
        .filter(|name| fuigo_tools::util::shell_env_policy::is_fuigo_owned_secret(name))
        .map(std::ffi::OsString::from)
        .collect();
    secrets.extend(fuigo_tools::util::shell_env_policy::inherited_fuigo_owned_secret_names());
    for name in secrets {
        cmd.env_remove(name);
    }
    cmd.env("FUIGO_OSC52_SINK", "1");
    cmd.env("LC_FUIGO_OSC52_SINK", "1");
    if let Some(appearance) = appearance {
        let value = appearance.as_env_value();
        cmd.env("FUIGO_APPEARANCE", value);
        cmd.env("LC_FUIGO_APPEARANCE", value);
    }
}

/// Give the wrapped program a fresh per-session nonce (and its `LC_` twin, which an SSH hop forwards).
fn apply_session_nonce(cmd: &mut portable_pty::CommandBuilder) -> String {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    cmd.env(crate::wrap_clipboard_image::NONCE_ENV, &nonce);
    cmd.env(crate::wrap_clipboard_image::NONCE_ENV_LC, &nonce);
    nonce
}

/// Run an arbitrary command inside a local PTY with OSC 52 output filtering.
///
/// This is the engine behind `fuigo wrap`: it spawns `program` (with `args`) attached to a local pseudo-terminal.
/// Size changes of the outer terminal are forwarded to the child.
/// Output goes through `Osc52Filter`, which intercepts OSC 52 clipboard sequences and writes their payload to the local system clipboard.
/// All other output passes through unchanged.
///
/// Returns the child exit code on success.
pub(crate) fn run_wrapped_command(program: &str, args: &[String]) -> Result<i32> {
    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));

    // Open PTY pair.
    let pty_system = native_pty_system();
    let pair = pty_system.openpty(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    })?;

    // Build the command.
    let mut cmd = CommandBuilder::new(program);
    args.iter().for_each(|arg| cmd.arg(arg));

    apply_wrap_child_env(&mut cmd, crate::theme::system_appearance::detect_desktop());
    // Per-session nonce: only a host-image request that echoes it is answered
    let nonce = apply_session_nonce(&mut cmd);

    // Not session-scoped: this is the wrapped process itself.
    #[allow(clippy::disallowed_methods)]
    let mut child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);

    // Obtain reader from the master PTY
    // All master *writes* (keystrokes and host-image inject frames) go through one dedicated writer thread via a channel
    // Cross-thread use of portable-pty's `Write` impl observed EIO (errno 5) on macOS even for small inject payloads
    // Confining `write_all` to a single owner thread avoids that
    // Handles are intentionally detached: `fuigo wrap` is short-lived and exits with the child
    let pty_reader = pair.master.try_clone_reader()?;

    // We deliberately do NOT block SIGWINCH here
    // The resize handler (`sigwinch_loop`) installs a real signal handler via `signal-hook`, which must be free to run when the signal is delivered
    // Blocking it and waiting via `sigwait` looks correct but silently fails on macOS (see `sigwinch_loop`)

    // Tracks the DEC private modes / kitty pushes flowing through the output filter, so every exit path can reset exactly what the child left latched
    // (A connection drop kills the child before its reset bytes arrive.)
    let tracker = Arc::new(ModeTracker::new());

    // Switch to raw mode so keystrokes pass through unchanged.
    crossterm::terminal::enable_raw_mode()?;
    let _restore_guard = TerminalRestoreGuard {
        tracker: Arc::clone(&tracker),
    };

    // Terminating signals (external kill, terminal-close HUP) bypass Drop, so
    // handle them explicitly: forward to the child, restore, exit 128+N.
    // Handlers are installed here on the main thread so no signal can slip
    // through before the loop thread gets scheduled.
    #[cfg(unix)]
    let child_reaped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(unix)]
    {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let child_pid = child.process_id();
        let tracker = Arc::clone(&tracker);
        let child_reaped = Arc::clone(&child_reaped);
        match signal_hook::iterator::Signals::new([SIGHUP, SIGINT, SIGTERM]) {
            Ok(signals) => {
                std::thread::spawn(move || {
                    terminate_signal_loop(signals, tracker, child_pid, child_reaped)
                });
            }
            Err(e) => tracing::debug!("failed to install wrap termination handler: {e}"),
        }
    }

    let (write_tx, write_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE_BOUND);
    {
        let mut writer = pair.master.take_writer()?;
        std::thread::spawn(move || {
            while let Ok(bytes) = write_rx.recv() {
                // `write_all` runs only on this thread, so libc never interleaves chunks from two writers
                // EIO here almost always means the slave has closed (child exited); stop
                if writer
                    .write_all(&bytes)
                    .and_then(|_| writer.flush())
                    .is_err()
                {
                    break;
                }
            }
        });
    }
    // Forward local stdin to the writer thread
    let stdin_tx = write_tx.clone();
    let _stdin_handle = std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // SIGWINCH handling thread: resize the PTY when the outer terminal changes size.
    // We move `pair.master` here since we've already cloned the reader and taken the writer above
    #[cfg(unix)]
    {
        let master = pair.master;
        std::thread::spawn(move || {
            sigwinch_loop(master);
        });
    }

    // Output forwarding with OSC 52 filtering: the PTY reader feeds the filter, which feeds stdout
    // Host-image requests spawn a short-lived worker for the clipboard I/O (osascript can take hundreds of ms)
    // The worker then enqueues the bracketed-paste frame on the writer thread, with no trailing newline
    // The filter admits one worker at a time, at most one per interval, and the queue to the writer is bounded
    {
        let mut stdout = std::io::stdout().lock();
        let mut filter = Osc52Filter::new()
            .with_wrap_nonce(nonce, crate::wrap_clipboard_image::outer_wrap_nonce())
            .with_wrap_image_handler(move |ticket| {
                let tx = write_tx.clone();
                std::thread::spawn(move || {
                    // The ticket ends the filter's in-flight state when this worker is done
                    let _ticket = ticket;
                    // No trailing newline: the frame pastes, it never submits
                    let bytes = crate::wrap_filter::host_clipboard_image_frame();
                    // A full queue means the wrapped program is not reading: drop the frame, never block or grow
                    let _ = tx.try_send(bytes);
                });
            })
            .with_mode_tracker(Arc::clone(&tracker));
        let mut forward = |bytes: &[u8]| -> std::io::Result<()> {
            let filtered = filter.feed(bytes);
            if !filtered.is_empty() {
                stdout.write_all(&filtered)?;
                let _ = stdout.flush();
            }
            Ok(())
        };
        #[cfg(not(unix))]
        {
            // A wait error after spawn must not send the command through the exec fallback again.
            let result = forward_conpty(
                pty_reader,
                pair.master,
                move || Ok(child.wait()?.exit_code() as i32),
                &mut forward,
            );
            Ok(result.unwrap_or_else(|e| {
                tracing::warn!("wrapped command failed: {e}");
                1
            }))
        }
        #[cfg(unix)]
        {
            let mut pty_reader = pty_reader;
            read_output(&mut pty_reader, &mut forward);
            drop(filter);
            drop(stdout);
            let status = child.wait()?;
            // Once reaped, the pid might belong to another process.
            child_reaped.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(status.exit_code() as i32)
        }
    }
}

fn read_output(mut reader: impl Read, mut send: impl FnMut(&[u8]) -> std::io::Result<()>) {
    let mut buf = [0u8; 8192];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 || send(&buf[..n]).is_err() {
            break;
        }
    }
}

#[cfg(any(not(unix), test))]
fn forward_conpty(
    reader: impl Read + Send + 'static,
    master: impl Send + 'static,
    wait: impl FnOnce() -> Result<i32> + Send + 'static,
    mut forward: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> Result<i32> {
    use std::time::{Duration, Instant};

    enum Event {
        Output(Vec<u8>),
        Exit(Result<i32>),
    }
    let (tx, rx) = std::sync::mpsc::sync_channel(64);
    let output = tx.clone();
    std::thread::spawn(move || {
        read_output(reader, |bytes| {
            output
                .send(Event::Output(bytes.to_vec()))
                .map_err(|_| std::io::ErrorKind::BrokenPipe.into())
        });
    });
    // ConPTY can hold the output pipe open until its master closes, and closing can itself block.
    std::thread::spawn(move || {
        let _ = tx.send(Event::Exit(wait()));
        drop(tx);
        drop(master);
    });

    let status = loop {
        match rx.recv()? {
            Event::Output(bytes) => forward(&bytes)?,
            Event::Exit(status) => break status,
        }
    };
    // Drain final frames, but a surviving writer cannot keep wrap alive after the child exits.
    let deadline = Instant::now() + Duration::from_millis(250);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let Ok(Event::Output(bytes)) = rx.recv_timeout(left) else {
            break;
        };
        forward(&bytes)?;
    }
    status
}

/// Wait for `SIGWINCH` and resize the PTY master to match the outer terminal.
///
/// Uses `signal-hook` to install a real signal handler (self-pipe based).
///
/// A previous implementation blocked SIGWINCH and dequeued it with `nix`'s `sigwait`.
/// That pattern is POSIX-correct but silently fails on macOS.
/// SIGWINCH's default disposition is "ignore", and macOS discards a blocked default-ignore signal rather than leaving it pending for `sigwait`.
/// The handler never woke, so the inner PTY was never resized and the remote TUI kept rendering at the original size.
/// The user saw overlapping, stale frames after resizing their terminal.
/// Installing an actual handler overrides the default-ignore disposition, which is what makes it work.
#[cfg(unix)]
fn sigwinch_loop(master: Box<dyn portable_pty::MasterPty + Send>) {
    use portable_pty::PtySize;

    let mut signals = match signal_hook::iterator::Signals::new([signal_hook::consts::SIGWINCH]) {
        Ok(signals) => signals,
        Err(e) => {
            tracing::debug!("failed to install SIGWINCH handler: {e}");
            return;
        }
    };

    for _ in signals.forever() {
        if let Ok((cols, rows)) = crossterm::terminal::size() {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
    }
}

/// Guard that restores terminal state when dropped (including on panic).
///
/// Covers child EOF (what a dropped connection turns into), a `wait()` error, and panics.
/// It emits resets for whatever the child left latched, then leaves raw mode.
/// The tracker's run-once claim is shared with the termination-signal thread so the restore never runs twice.
struct TerminalRestoreGuard {
    tracker: Arc<ModeTracker>,
}

impl Drop for TerminalRestoreGuard {
    fn drop(&mut self) {
        restore_terminal(&self.tracker);
    }
}

/// Idempotently restore the outer terminal: emit resets for the latched modes (only while stdout is still a TTY), then leave raw mode.
///
/// Exactly one caller wins the tracker's claim and emits; every other exit path blocks (bounded) until the winner finishes.
/// Both callers sit directly in front of a `process::exit` (`wrap_cmd::run` after the drop guard, `terminate_signal_loop` after this call).
/// An exit racing the winner would kill the process mid-restore, keeping raw mode and leaving the resets partial.
fn restore_terminal(tracker: &ModeTracker) {
    use std::io::IsTerminal;

    if !tracker.begin_restore() {
        wait_restore_done(tracker, std::time::Duration::from_millis(100));
        return;
    }
    let bytes = crate::wrap_restore::restore_bytes(tracker.snapshot());
    if !bytes.is_empty() && std::io::stdout().is_terminal() {
        write_stdout_unlocked(&bytes);
    }
    let _ = crossterm::terminal::disable_raw_mode();
    tracker.finish_restore();
}

/// Bounded wait for a claimed restore to complete; `true` when it did.
///
/// The bound matters: the claim winner's `write(2)` can block indefinitely on a flow-controlled TTY.
/// An unbounded wait here would reintroduce the hang (a wrap process that never exits) the unlocked write exists to avoid.
/// On timeout the caller proceeds to exit with a possibly-partial restore, no worse than losing the race outright.
fn wait_restore_done(tracker: &ModeTracker, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if tracker.restore_done() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Best-effort write of restore bytes to stdout, bypassing Rust's stdout lock.
///
/// The signal path can fire while the read loop holds the locked stdout (blocked on a PTY read).
/// Taking the lock there would trade a broken terminal for a wrap process that never exits.
/// The cost of not locking: this write can interleave with a chunk the read loop is writing, garbling part of the restore.
/// It can land mid-escape-sequence after a short `write(2)`, or ahead of bytes still buffered between the loop's `write_all` and `flush`.
/// Accepted: this only arises on the signal path of a process that exits immediately after.
/// A partially-garbled restore attempt still beats the deadlock.
#[cfg(unix)]
fn write_stdout_unlocked(bytes: &[u8]) {
    let mut written = 0;
    while written < bytes.len() {
        // SAFETY: plain write(2) on fd 1 with an in-bounds slice.
        let rc = unsafe {
            libc::write(
                1,
                bytes[written..].as_ptr() as *const libc::c_void,
                bytes.len() - written,
            )
        };
        if rc > 0 {
            written += rc as usize;
        } else if rc < 0
            && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        } else {
            break;
        }
    }
}

/// Without a signal path (no Unix signals), the restore only runs on the main-thread drop path after the read loop released the lock.
/// The ordinary locked stdout is therefore safe here.
#[cfg(not(unix))]
fn write_stdout_unlocked(bytes: &[u8]) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(bytes);
    let _ = stdout.flush();
}

/// Handle a terminating signal delivered to wrap itself (external kill, terminal-close HUP).
/// It forwards the same signal to the child, restores the terminal from the latched-mode state, and exits `128 + N`.
///
/// Keyboard Ctrl-C never lands here: raw mode delivers it to wrap as a `0x03` byte that is forwarded to the child.
/// Without this thread a signal death would skip `Drop` entirely, leaking raw mode and every latched mode.
/// Runs on a normal thread via `signal_hook::iterator` (same pattern as `sigwinch_loop`), so no async-signal-safety constraints apply.
///
/// Accepted race with the read loop: the filter reports a mode to the tracker before the loop writes that chunk to stdout.
/// The snapshot taken here can therefore include an enable the terminal never received.
/// For kitty that direction means emitting a pop the terminal never saw pushed, which can pop an enclosing context's entry.
/// The window is the microseconds between report and write inside a process being externally killed.
/// Deferring the report until after the write would miss resets instead, and puts a per-CSI buffer on the hot output path.
#[cfg(unix)]
fn terminate_signal_loop(
    mut signals: signal_hook::iterator::Signals,
    tracker: Arc<ModeTracker>,
    child_pid: Option<u32>,
    child_reaped: Arc<std::sync::atomic::AtomicBool>,
) {
    if let Some(signal) = signals.forever().next() {
        // Skip the forward once the child is reaped: its pid is recyclable and the kill could hit a bystander
        // The check narrows the reuse window but cannot close it (a reap can land between it and the kill)
        // Every signal-forwarding wrapper accepts that residual window
        if let Some(pid) = child_pid
            && !child_reaped.load(std::sync::atomic::Ordering::SeqCst)
        {
            // Forward first so the child can run its own teardown while we restore
            // Its late output goes to a PTY we are abandoning
            // SAFETY: kill(2) has no memory-safety preconditions; pid is positive (never the 0/-1 broadcast forms)
            unsafe { libc::kill(pid as libc::pid_t, signal) };
        }
        restore_terminal(&tracker);
        std::process::exit(128 + signal);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn conpty_forwards_clipboard_and_returns_child_status_without_eof() {
        use std::sync::mpsc::{RecvTimeoutError, channel};
        use std::time::Duration;

        let timeout = Duration::from_secs(3);
        let (reader, mut writer) = std::io::pipe().unwrap();
        let (master, closed) = channel::<()>();
        let (copied, clipboard) = channel();
        let (done, result) = channel();
        std::thread::spawn(move || {
            let mut filter =
                Osc52Filter::with_sink(move |data| copied.send(data.to_vec()).unwrap());
            let mut output = Vec::new();
            let status = forward_conpty(
                reader,
                master,
                move || {
                    assert_eq!(clipboard.recv_timeout(timeout).unwrap(), b"hello");
                    Ok(7)
                },
                |bytes| {
                    output.extend(filter.feed(bytes));
                    Ok(())
                },
            );
            done.send((status, output)).unwrap();
        });
        writer.write_all(b"start\x1b]52;c;aGVsbG8=\x07").unwrap();
        assert_eq!(
            closed.recv_timeout(timeout),
            Err(RecvTimeoutError::Disconnected)
        );
        writer.write_all(b"end").unwrap();
        let (status, output) = result.recv_timeout(timeout).unwrap();
        assert_eq!(status.unwrap(), 7);
        assert_eq!(output, b"startend");
        drop(writer);
    }

    #[test]
    fn wrapped_child_gets_a_session_nonce_and_the_reply_has_no_trailing_newline() {
        let mut cmd = portable_pty::CommandBuilder::new("true");
        let nonce = apply_session_nonce(&mut cmd);
        assert!(nonce.len() >= 32);
        assert_eq!(
            env_str(&cmd, "FUIGO_WRAP_NONCE").as_deref(),
            Some(nonce.as_str())
        );
        assert_eq!(
            env_str(&cmd, "LC_FUIGO_WRAP_NONCE").as_deref(),
            Some(nonce.as_str())
        );
        // Source guard: the reply worker never appends a newline to the frame
        let source = include_str!("pty_wrap.rs");
        let worker = &source[source.find("host_clipboard_image_frame()").unwrap()..];
        let worker = &worker[..worker.find("try_send").unwrap()];
        assert!(!worker.contains(".push("), "{worker}");
    }

    use super::*;

    #[test]
    fn wait_restore_done_returns_immediately_when_finished() {
        let tracker = ModeTracker::new();
        assert!(tracker.begin_restore());
        tracker.finish_restore();
        assert!(wait_restore_done(
            &tracker,
            std::time::Duration::from_millis(100)
        ));
    }

    #[test]
    fn wait_restore_done_times_out_when_winner_never_finishes() {
        let tracker = ModeTracker::new();
        assert!(tracker.begin_restore());
        // No finish_restore: the bounded wait must give up, not hang.
        assert!(!wait_restore_done(
            &tracker,
            std::time::Duration::from_millis(5)
        ));
    }

    fn env_str(cmd: &portable_pty::CommandBuilder, key: &str) -> Option<String> {
        cmd.get_env(key)
            .and_then(|value| value.to_str().map(str::to_owned))
    }

    #[test]
    fn apply_wrap_child_env_dark_overrides_parent_light_on_both_names() {
        let mut cmd = portable_pty::CommandBuilder::new("true");
        cmd.env("FUIGO_APPEARANCE", "light");
        cmd.env("LC_FUIGO_APPEARANCE", "light");
        apply_wrap_child_env(&mut cmd, Some(SystemAppearance::Dark));
        assert_eq!(env_str(&cmd, "FUIGO_APPEARANCE").as_deref(), Some("dark"));
        assert_eq!(
            env_str(&cmd, "LC_FUIGO_APPEARANCE").as_deref(),
            Some("dark")
        );
        assert_eq!(env_str(&cmd, "FUIGO_OSC52_SINK").as_deref(), Some("1"));
        assert_eq!(env_str(&cmd, "LC_FUIGO_OSC52_SINK").as_deref(), Some("1"));
    }

    #[test]
    fn apply_wrap_child_env_light_overrides_parent_dark_on_both_names() {
        let mut cmd = portable_pty::CommandBuilder::new("true");
        cmd.env("FUIGO_APPEARANCE", "dark");
        cmd.env("LC_FUIGO_APPEARANCE", "dark");
        apply_wrap_child_env(&mut cmd, Some(SystemAppearance::Light));
        assert_eq!(env_str(&cmd, "FUIGO_APPEARANCE").as_deref(), Some("light"));
        assert_eq!(
            env_str(&cmd, "LC_FUIGO_APPEARANCE").as_deref(),
            Some("light")
        );
    }

    #[test]
    fn apply_wrap_child_env_none_does_not_stamp_from_parent_snapshot() {
        let mut cmd = portable_pty::CommandBuilder::new("true");
        cmd.env("FUIGO_APPEARANCE", "dark");
        cmd.env_remove("LC_FUIGO_APPEARANCE");
        apply_wrap_child_env(&mut cmd, None);
        assert_eq!(env_str(&cmd, "FUIGO_APPEARANCE").as_deref(), Some("dark"));
        assert_eq!(env_str(&cmd, "LC_FUIGO_APPEARANCE"), None);
        assert_eq!(env_str(&cmd, "FUIGO_OSC52_SINK").as_deref(), Some("1"));
    }
}

/// P120: `fuigo wrap` runs the user's own program; it must not inherit Fuigo's own secrets either.
#[cfg(all(test, unix))]
mod p120_tests {
    use super::*;
    use fuigo_secrets::test_probe as probe;

    #[test]
    fn p120_wrapped_program_does_not_inherit_fuigo_secrets() {
        const NAME: &str =
            "pty_wrap::p120_tests::p120_wrapped_program_does_not_inherit_fuigo_secrets";
        const REGISTERED: &str = "P120_WRAP_BEARER";
        if probe::in_parent(NAME, &[REGISTERED]) {
            return;
        }
        fuigo_tools::util::shell_env_policy::register_credential_env_names([REGISTERED]);
        let mut cmd = portable_pty::CommandBuilder::new("true");
        apply_wrap_child_env(&mut cmd, None);
        let present: Vec<&str> = probe::SECRETS
            .iter()
            .copied()
            .filter(|name| cmd.get_env(name).is_some())
            .collect();
        assert!(
            present.is_empty(),
            "the wrapped program would inherit {present:?}"
        );
        assert!(
            cmd.get_env(REGISTERED).is_some(),
            "control: the user's own registered credential name stays"
        );
        assert_eq!(
            cmd.get_env("P120_BENIGN").and_then(|v| v.to_str()),
            Some("kept"),
            "control"
        );
        assert!(
            cmd.get_env("FUIGO_OSC52_SINK").is_some(),
            "control: the wrapper's own variables stay"
        );
    }
    /// P120: a secret that only the builder's own base environment holds (on Windows, the registry
    /// environment `CommandBuilder::new` loads) is removed too.
    #[test]
    fn p120_wrapped_program_loses_secrets_only_the_builder_holds() {
        const NAME: &str =
            "pty_wrap::p120_tests::p120_wrapped_program_loses_secrets_only_the_builder_holds";
        const REGISTERED: &str = "P120_BUILDER_ONLY_BEARER";
        if probe::in_parent(NAME, &[]) {
            return;
        }
        fuigo_tools::util::shell_env_policy::register_credential_env_names([REGISTERED]);
        let mut cmd = portable_pty::CommandBuilder::new("true");
        // Not in this process's environment: the builder alone holds it, as a registry-only variable would be.
        cmd.env(REGISTERED, "fake-p120-registry");
        cmd.env("FUIGO_API_KEY", "fake-p120-registry");
        apply_wrap_child_env(&mut cmd, None);
        assert!(
            cmd.get_env(REGISTERED).is_some(),
            "the user's own registered name held by the builder stays"
        );
        assert!(
            cmd.get_env("FUIGO_API_KEY").is_none(),
            "a first-party key held only by the builder survives"
        );
    }
}
