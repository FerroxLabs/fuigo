use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::process::{self, Command, Stdio};

use super::*;

fn child(home: &Path, action: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "lock::tests::lock_child"])
        .env("SCREEN_TEST_ROOT", home)
        .env("SCREEN_TEST_ACTION", action)
        .current_dir(home);
    cmd
}

#[test]
fn lock_child() {
    let Some(root) = std::env::var_os("SCREEN_TEST_ROOT") else {
        return;
    };
    let home = Path::new(&root);
    match std::env::var("SCREEN_TEST_ACTION").unwrap().as_str() {
        "contend" => {
            assert!(
                matches!(ScreenLock::take_in(home), Err(Taken::Held { by: Some(p) }) if p == "fuigo")
            );
        }
        "crash" => {
            let _guard = ScreenLock::take_in(home).unwrap();
            process::abort();
        }
        #[cfg(unix)]
        "desktop-scratch" => {
            let lock = ScreenLock::take_at(home, false).unwrap();
            fs::write(lock.scratch_dir().join("capture"), b"picture").unwrap();
            process::exit(42);
        }
        "unfinished" => {
            let lock = ScreenLock::take_at(home, false).unwrap();
            let guard = Arc::downgrade(&lock.guard);
            let stop = ScreenLock::watch_input(false).unwrap().unwrap();
            drop(lock);
            assert!(!stop.finish(false));
            for _ in 0..2 {
                assert!(matches!(
                    ScreenLock::take_at(home, false),
                    Err(Taken::Unfinished)
                ));
                assert!(matches!(ScreenLock::take_in(home), Err(Taken::Held { .. })));
            }
            let lock = ScreenLock::take_at(home, true).unwrap();
            assert!(guard.ptr_eq(&Arc::downgrade(&lock.guard)));
            assert!(!lock.guard.pending.exists());
            let stop = ScreenLock::watch_input(false).unwrap().unwrap();
            drop(lock);
            assert!(stop.finish(true));
            drop(ScreenLock::take_at(home, false).unwrap());
        }
        "pending" => {
            let _lock = ScreenLock::take_at(home, false).unwrap();
            let _stop = ScreenLock::watch_input(false).unwrap().unwrap();
            process::abort();
        }
        "inherit" => {
            io::stdin().read_line(&mut String::new()).unwrap();
            let _guard = ScreenLock::take_in(home).unwrap();
        }
        "home" => {
            assert_eq!(
                system_home().unwrap().into_os_string(),
                std::env::var_os("SCREEN_EXPECTED").unwrap()
            );
            let _guard = ScreenLock::take_in(home).unwrap();
        }
        _ => panic!("unknown child action"),
    }
    // A harness that filtered out this test would exit successfully.
    process::exit(42);
}

#[cfg(unix)]
#[test]
fn desktop_scratch_is_recoverable_after_an_abrupt_exit() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let temp = root.path().join("temp");
    fs::create_dir(&temp).unwrap();
    let status = child(root.path(), "desktop-scratch")
        .env("TMPDIR", &temp)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));
    assert_eq!(
        fs::remove_dir(&temp).unwrap_err().kind(),
        io::ErrorKind::DirectoryNotEmpty
    );
    cleanup_in(&temp);
    fs::remove_dir(temp).unwrap();
}

#[test]
fn an_unconfirmed_stop_keeps_the_same_lock_until_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let status = child(dir.path(), "unfinished").status().unwrap();
    assert_eq!(status.code(), Some(42));
}

#[test]
fn a_crash_leaves_the_marker_until_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    assert!(!child(home, "pending").status().unwrap().success());
    for _ in 0..2 {
        assert!(matches!(ScreenLock::take_in(home), Err(Taken::Unfinished)));
    }
    drop(ScreenLock::take_with(home, || true).unwrap());
    drop(ScreenLock::take_in(home).unwrap());
}

#[test]
fn contender_cannot_replace_the_record_and_drop_releases_the_same_file() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let guard = ScreenLock::take_in(home).unwrap();
    let dir = home.join(DIRECTORY);
    let path = dir.join("lock");
    let info = dir.join("info.json");
    let bytes = fs::read(&info).unwrap();
    let record: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(record.as_object().unwrap().len(), 4);
    assert_eq!(record["protocol"], 1);
    assert_eq!(record["product"], "fuigo");
    assert_eq!(record["pid"], process::id());
    let time = record["started_at"].as_str().unwrap();
    assert!(time.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(time).is_ok());
    #[cfg(unix)]
    {
        use nix::libc;
        use std::os::fd::AsRawFd as _;
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        let other = File::open(&path).unwrap();
        // SAFETY: the independent descriptor stays open for this nonblocking probe.
        let result = unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(result, -1);
        assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
    }
    #[cfg(windows)]
    assert_eq!(File::open(&path).unwrap_err().raw_os_error(), Some(32));
    assert_eq!(child(home, "contend").status().unwrap().code(), Some(42));
    assert_eq!(fs::read(info).unwrap(), bytes);
    drop(guard);
    assert!(path.is_file());
    fs::write(&path, b"existing").unwrap();
    drop(ScreenLock::take_in(home).unwrap());
    assert_eq!(fs::read(path).unwrap(), b"existing");
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "The test reaps the child after dropping the lock"
)]
fn exec_child_does_not_keep_the_lock() {
    let root = tempfile::tempdir().unwrap();
    let guard = ScreenLock::take_in(root.path()).unwrap();
    let mut probe = child(root.path(), "inherit")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    drop(guard);
    // wait closes the pipe, letting the still-running child try a fresh open.
    assert_eq!(probe.wait().unwrap().code(), Some(42));
}

#[test]
fn crash_releases_the_lock_and_a_dead_pid_cannot_name_the_holder() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let status = child(home, "crash").status().unwrap();
    assert!(!status.success());
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(status.signal(), Some(nix::libc::SIGABRT));
    }
    let dir = home.join(DIRECTORY);
    assert!(dir.join("lock").is_file());
    let info = dir.join("info.json");
    let stale = fs::read(&info).unwrap();
    assert_eq!(holder(&info), None);
    let _guard = ScreenLock::take_in(home).unwrap();
    fs::write(&info, stale).unwrap();
    assert!(matches!(
        ScreenLock::take_in(home),
        Err(Taken::Held { by: None })
    ));
    let future = json!({"protocol": 2, "pid": process::id(), "product": "murage"});
    fs::write(&info, future.to_string()).unwrap();
    assert!(matches!(ScreenLock::take_in(home), Err(Taken::Held { by: Some(p) }) if p == "murage"));
    fs::write(&info, b"{").unwrap();
    assert!(matches!(
        ScreenLock::take_in(home),
        Err(Taken::Held { by: None })
    ));
}

#[test]
fn environment_cannot_move_the_protocol_path() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let mut cmd = child(home, "home");
    cmd.env("SCREEN_EXPECTED", system_home().unwrap());
    for name in ["HOME", "XDG_STATE_HOME", "USERPROFILE", "LOCALAPPDATA"] {
        cmd.env(name, home.join("elsewhere"));
    }
    assert_eq!(cmd.status().unwrap().code(), Some(42));
    #[cfg(target_os = "linux")]
    assert!(home.join(".local/state/screen-control/lock").is_file());
    #[cfg(target_os = "macos")]
    assert!(
        home.join("Library/Application Support/ScreenControl/lock")
            .is_file()
    );
    #[cfg(windows)]
    assert!(home.join("AppData/Local/ScreenControl/lock").is_file());
    assert!(!home.join("elsewhere").exists());
}

#[test]
fn refuses_directory_and_file_links() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let dir = home.join(DIRECTORY);
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    let target = home.join("target");
    fuigo_secrets::owner_only::create_owner_only_dir(&target).unwrap();
    symlink_dir(&target, &dir).unwrap();
    assert!(matches!(ScreenLock::take_in(home), Err(Taken::Refused(_))));
    assert!(target.read_dir().unwrap().next().is_none());

    for name in ["lock", "info.json"] {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let dir = home.join(DIRECTORY);
        fs::create_dir_all(dir.parent().unwrap()).unwrap();
        fuigo_secrets::owner_only::create_owner_only_dir(&dir).unwrap();
        let target = home.join("target");
        fs::write(&target, b"untouched").unwrap();
        symlink_file(&target, dir.join(name)).unwrap();
        assert!(matches!(ScreenLock::take_in(home), Err(Taken::Refused(_))));
        assert_eq!(fs::read(target).unwrap(), b"untouched");
        assert!(dir.join(name).is_symlink());
        if name == "lock" {
            assert!(!dir.join("info.json").exists());
        }
    }
}

#[test]
fn refuses_a_second_name_for_an_existing_file() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let dir = home.join(DIRECTORY);
    fs::create_dir_all(dir.parent().unwrap()).unwrap();
    fuigo_secrets::owner_only::create_owner_only_dir(&dir).unwrap();
    let target = home.join("target");
    File::create_new(&target).unwrap();
    fs::hard_link(target, dir.join("lock")).unwrap();
    assert!(matches!(ScreenLock::take_in(home), Err(Taken::Refused(_))));
}

#[cfg(windows)]
#[test]
fn network_profiles_are_refused_before_open() {
    let home = Path::new(r"\\server\share\profile");
    assert!(matches!(local(home), Err(Taken::Refused(reason)) if reason.contains("network")));
}

#[cfg(unix)]
#[test]
fn a_shared_open_file_does_not_outlive_the_guard() {
    let root = tempfile::tempdir().unwrap();
    let guard = ScreenLock::take_in(root.path()).unwrap();
    let shared = guard.file.try_clone().unwrap();
    drop(guard);
    drop(ScreenLock::take_in(root.path()).unwrap());
    drop(shared);
}

#[cfg(target_os = "linux")]
#[test]
fn a_refusal_releases_a_shared_open_file() {
    use std::os::fd::BorrowedFd;
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let guard = ScreenLock::take_in(home).unwrap();
    fs::create_dir(&guard.pending).unwrap();
    drop(guard);
    let lock = home.join(DIRECTORY).join("lock");
    let mut shared = None;
    let refused = ScreenLock::take_with(home, || {
        let entry = fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .find(|e| fs::read_link(e.path()).is_ok_and(|p| p == lock))
            .unwrap();
        let fd = entry.file_name().to_str().unwrap().parse().unwrap();
        // SAFETY: this thread holds the lock file open for the whole probe.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        shared = Some(fd.try_clone_to_owned().unwrap());
        false
    });
    assert!(matches!(refused, Err(Taken::Unfinished)));
    assert!(shared.is_some());
    drop(ScreenLock::take_with(home, || true).unwrap());
}
