//! Raw mono s16le at 24 kHz. The playback future owns the player for cancellation.

use crate::tts::TtsError;
use std::io;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

#[cfg(unix)]
use tokio::process::{Child, Command};

#[cfg(unix)]
struct Player(Option<Child>);

#[cfg(unix)]
impl Drop for Player {
    fn drop(&mut self) {
        let Some(mut child) = self.0.take().filter(|child| child.id().is_some()) else {
            return;
        };
        let _ = child.start_kill();
        // Cancellation can be the runtime's last poll. Reap independently of its orphan queue.
        let _ = std::thread::Builder::new().spawn(move || {
            let start = std::time::Instant::now();
            while matches!(child.try_wait(), Ok(None))
                && start.elapsed() < fuigo_tty_utils::KILL_REAP_TIMEOUT
            {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }
}

#[cfg(unix)]
fn spawn(mut cmd: Command) -> io::Result<Player> {
    use std::process::Stdio;
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    fuigo_tty_utils::detach_command(&mut cmd);
    #[allow(clippy::disallowed_methods)]
    // Owned and reaped by Player.
    cmd.spawn().map(|child| Player(Some(child)))
}

#[cfg(target_os = "macos")]
async fn player() -> io::Result<Player> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg(crate::SPEAKER_PLAY_SUBCOMMAND);
    spawn(cmd)
}

#[cfg(target_os = "linux")]
const PLAYERS: [(&str, &[&str]); 2] = [
    (
        "pw-play",
        &[
            "--raw",
            "--rate",
            "24000",
            "--channels",
            "1",
            "--format",
            "s16",
            "-",
        ],
    ),
    (
        "aplay",
        &[
            "-q", "-t", "raw", "-f", "S16_LE", "-c", "1", "-r", "24000", "-",
        ],
    ),
];

#[cfg(target_os = "linux")]
async fn player() -> io::Result<Player> {
    let mut failure = io::Error::new(
        io::ErrorKind::NotFound,
        "Install pw-play or aplay for voice replies",
    );
    for (name, args) in PLAYERS {
        let mut child = match super::capture_linux::spawn_on_path(name, |program| {
            let mut cmd = Command::new(program);
            cmd.args(args);
            spawn(cmd)
        }) {
            Ok(child) => child,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    failure = e;
                }
                continue;
            }
        };
        // Older PipeWire rejects --raw. Fall back before any audio is handed over.
        if name == "pw-play" {
            tokio::time::sleep(Duration::from_millis(75)).await;
            if let Some(status) = child
                .0
                .as_mut()
                .ok_or_else(|| io::Error::other("missing player child"))?
                .try_wait()?
            {
                failure = io::Error::other(format!("pw-play exited at startup ({status})"));
                continue;
            }
        }
        return Ok(child);
    }
    Err(failure)
}

async fn bounded<T>(deadline: Instant, operation: impl Future<Output = T>) -> io::Result<T> {
    timeout_at(deadline, operation)
        .await
        .map_err(io::Error::from)
}

pub(crate) async fn forward(
    mut response: reqwest::Response,
    #[cfg(unix)] mut stdin: impl tokio::io::AsyncWrite + Unpin,
    #[cfg(windows)] tx: tokio::sync::mpsc::Sender<Vec<u8>>,
) -> Result<Instant, TtsError> {
    #[cfg(unix)]
    use tokio::io::AsyncWriteExt;
    // One startup/underrun margin plus actual PCM duration, including chunked responses.
    let mut deadline = Instant::now() + Duration::from_secs(10);
    while let Some(chunk) = bounded(deadline, response.chunk()).await?? {
        deadline += Duration::from_secs_f64(chunk.len() as f64 / 48_000.0);
        #[cfg(unix)]
        bounded(deadline, stdin.write_all(&chunk)).await??;
        #[cfg(windows)]
        for part in chunk.chunks(4096) {
            if bounded(deadline, tx.send(part.to_vec())).await?.is_err() {
                return Ok(deadline);
            }
        }
    }
    Ok(deadline)
}

#[cfg(unix)]
pub(crate) async fn play(response: reqwest::Response) -> Result<(), TtsError> {
    let mut player = player().await?;
    let child = player
        .0
        .as_mut()
        .ok_or_else(|| io::Error::other("missing player child"))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing player stdin"))?;
    let deadline = forward(response, stdin).await?;
    let status = bounded(deadline, child.wait()).await??;
    if !status.success() {
        return Err(io::Error::other(format!("speaker exited with {status}")).into());
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) async fn play(response: reqwest::Response) -> Result<(), TtsError> {
    let (tx, done) = super::playback_cpal::open()?;
    let deadline = forward(response, tx).await?;
    bounded(deadline, done).await?.map_err(io::Error::other)??;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn run_speaker_child() -> i32 {
    use std::io::Read;
    let Ok((tx, done)) = super::playback_cpal::open() else {
        return 1;
    };
    let mut input = io::stdin().lock();
    let mut buf = [0; 4096];
    loop {
        match input.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.blocking_send(buf[..n].to_vec()).is_err() {
                    return 1;
                }
            }
            Err(_) => return 1,
        }
    }
    drop(tx);
    if matches!(done.blocking_recv(), Ok(Ok(()))) {
        0
    } else {
        1
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};
    use tokio_tungstenite::tungstenite::http;

    fn write_program(path: PathBuf, contents: &str, mode: u32) {
        fs::write(&path, contents).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    // Give only this test a private PATH and cwd, even under the parallel test harness.
    fn in_fixture(setup: impl FnOnce(&Path, &Path) -> Vec<PathBuf>) -> bool {
        if std::env::var_os("FUIGO_TEST_PLAYER").is_some() {
            return true;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cwd = root.join("repo/app");
        fs::create_dir_all(&cwd).unwrap();
        let path = setup(root, &cwd);
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.arg("--exact")
            .arg(std::thread::current().name().unwrap())
            .current_dir(cwd)
            .env("FUIGO_TEST_PLAYER", "1")
            .env("PATH", std::env::join_paths(path).unwrap());
        fuigo_tty_utils::detach_std_command(&mut cmd);
        assert!(cmd.status().unwrap().success());
        false
    }

    #[tokio::test]
    async fn absolute_workspace_path_is_used_first() {
        if in_fixture(|root, _| {
            let bin = root.join("repo/bin");
            fs::create_dir(root.join("repo/.git")).unwrap();
            fs::create_dir(&bin).unwrap();
            write_program(bin.join("aplay"), "#!/bin/sh\nexit 0\n", 0o755);
            write_program(root.join("aplay"), "#!/bin/sh\nexit 1\n", 0o755);
            vec![bin, root.into()]
        }) {
            play(http::Response::new(Vec::<u8>::new()).into())
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn relative_and_empty_path_entries_are_skipped() {
        if in_fixture(|_, cwd| {
            let bin = cwd.join("bin");
            fs::create_dir(&bin).unwrap();
            for dir in [cwd, &bin] {
                write_program(dir.join("aplay"), "#!/bin/sh\nexit 1\n", 0o755);
            }
            vec!["".into(), "bin".into()]
        }) {
            let result = play(http::Response::new(Vec::<u8>::new()).into()).await;
            assert!(
                matches!(result, Err(TtsError::Playback(e)) if e.kind() == io::ErrorKind::NotFound)
            );
        }
    }

    #[tokio::test]
    async fn failed_spawns_fall_through_for_playback_and_capture() {
        if in_fixture(|root, _| {
            let denied = root.join("denied");
            let blocked = root.join("blocked");
            let interpreter = root.join("interpreter");
            fs::create_dir(&denied).unwrap();
            fs::create_dir(&blocked).unwrap();
            write_program(interpreter.clone(), "#!/bin/sh\nexit 1\n", 0o644);
            let script = format!("#!{}\n", interpreter.display());
            for name in ["aplay", "arecord"] {
                write_program(denied.join(name), "#!/bin/sh\nexit 1\n", 0o644);
                write_program(blocked.join(name), &script, 0o755);
            }
            write_program(root.join("aplay"), "#!/bin/sh\nexit 0\n", 0o755);
            write_program(
                root.join("arecord"),
                "#!/bin/sh\nexec /bin/sleep 120\n",
                0o755,
            );
            vec![denied, blocked, root.into()]
        }) {
            let playback = play(http::Response::new(Vec::<u8>::new()).into()).await;
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            let capture = super::super::capture_linux::spawn_pcm_capture(16_000, tx)
                .map(|handle| handle.stop());
            assert!(
                playback.is_ok() && capture.is_ok(),
                "{playback:?}, {capture:?}"
            );
        }
    }

    async fn stalled_player(bytes: usize, cancel: bool) {
        if !in_fixture(|root, _| {
            write_program(
                root.join("aplay"),
                "#!/bin/sh\necho $$ > pid; exec /bin/sleep 120\n",
                0o755,
            );
            vec![root.into()]
        }) {
            return;
        }
        let response = http::Response::new(vec![0u8; bytes]).into();
        let started = tokio::time::Instant::now();
        let mut playback = Box::pin(play(response));
        let start = Instant::now();
        let pid = loop {
            assert!(futures_util::poll!(&mut playback).is_pending());
            if let Some(pid) = fs::read_to_string("pid")
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                break pid;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            tokio::task::yield_now().await;
        };
        let proc = PathBuf::from(format!("/proc/{pid}"));
        assert!(proc.exists());
        if cancel {
            drop(playback);
        } else {
            let result = tokio::time::timeout(Duration::from_secs(90), playback)
                .await
                .unwrap();
            assert!(
                matches!(result, Err(TtsError::Playback(e)) if e.kind() == io::ErrorKind::TimedOut)
            );
            assert!(started.elapsed() > Duration::from_secs_f64(bytes as f64 / 48_000.0));
        }
        // No more runtime ticks after cancellation. A zombie still has a /proc entry.
        let start = Instant::now();
        while proc.exists() {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "player not reaped"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_write_kills_and_reaps_player() {
        stalled_player(2 * 1024 * 1024, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_wait_kills_and_reaps_player() {
        stalled_player(2, false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_reaps_player() {
        stalled_player(2, true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_during_stalled_write_reaps_player() {
        stalled_player(2 * 1024 * 1024, true).await;
    }

    #[test]
    fn pipewire_then_alsa_raw_mono_24khz() {
        assert_eq!(PLAYERS[0].0, "pw-play");
        assert_eq!(
            PLAYERS[0].1,
            [
                "--raw",
                "--rate",
                "24000",
                "--channels",
                "1",
                "--format",
                "s16",
                "-"
            ]
        );
        assert_eq!(PLAYERS[1].0, "aplay");
        assert_eq!(
            PLAYERS[1].1,
            [
                "-q", "-t", "raw", "-f", "S16_LE", "-c", "1", "-r", "24000", "-"
            ]
        );
    }
}
