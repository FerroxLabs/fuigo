use std::fs::File;
use std::io::{self, Read as _};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
#[cfg(windows)]
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

#[cfg(unix)]
use nix::{fcntl, fcntl::OFlag, sys::stat::Mode, unistd::getuid};
use serde_json::{Value, json};
#[cfg(windows)]
use windows::Win32::{Foundation::HANDLE, Storage::FileSystem as win};

#[cfg(target_os = "macos")]
const DIRECTORY: &str = "Library/Application Support/ScreenControl";
#[cfg(all(unix, not(target_os = "macos")))]
const DIRECTORY: &str = ".local/state/screen-control";
#[cfg(windows)]
const DIRECTORY: &str = "AppData/Local/ScreenControl";

const PREFIX: &str = "fuigo-";
const OWNER: &str = ".fuigo-screen";

fn scratch_parent() -> PathBuf {
    #[cfg(windows)]
    if let Some(local) = dirs::data_local_dir() {
        let temp = local.join("Temp");
        if temp.is_dir() {
            return temp;
        }
        return local;
    }
    std::env::temp_dir()
}

pub(crate) fn scratch() -> io::Result<(File, tempfile::TempDir)> {
    scratch_in(&scratch_parent())
}

fn scratch_in(parent: &Path) -> io::Result<(File, tempfile::TempDir)> {
    use std::io::Write as _;
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    // at-rest: outside-roots the desktop driver's private scratch folder in the system's temporary folder
    let dir = builder.prefix(PREFIX).rand_bytes(10).tempdir_in(parent)?;
    #[cfg(unix)]
    let dir = {
        let path = dir.path();
        let socket = path.join(path.file_name().unwrap()).with_extension("sock");
        if socket.as_os_str().len() > 103 {
            // at-rest: outside-roots the same scratch folder, where a socket path stays short enough
            builder.tempdir_in("/tmp")?
        } else {
            dir
        }
    };
    let mut owner = File::create_new(dir.path().join(OWNER))?;
    owner.try_lock().map_err(io::Error::other)?;
    owner.write_all(dir.path().file_name().unwrap().as_encoded_bytes())?;
    Ok((owner, dir))
}

pub(crate) fn cleanup_scratch() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    let parent = scratch_parent();
    cleanup_in(&parent);
    #[cfg(unix)]
    if parent != Path::new("/tmp") {
        cleanup_in(Path::new("/tmp"));
    }
}

fn cleanup_in(parent: &Path) {
    if fuigo_sqlite_journal::is_network_fs(parent) {
        return;
    }
    #[cfg(windows)]
    let Ok(_parent) = open_dir(parent) else {
        return;
    };
    let Ok(entries) = parent.read_dir() else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(PREFIX)) else {
            continue;
        };
        if suffix.len() != 10 || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
            continue;
        }
        let path = entry.path();
        #[cfg(unix)]
        if !path
            .symlink_metadata()
            .is_ok_and(|m| m.is_dir() && m.uid() == getuid().as_raw() && m.mode() & 0o777 == 0o700)
        {
            continue;
        }
        #[cfg(windows)]
        let Ok(dir) = open_dir(&path) else { continue };
        let mut options = File::options();
        #[cfg(unix)]
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
        #[cfg(windows)]
        options.custom_flags(win::FILE_FLAG_OPEN_REPARSE_POINT.0);
        let Ok(mut owner) = options.read(true).write(true).open(path.join(OWNER)) else {
            continue;
        };
        let mut marker = Vec::new();
        if owner
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() == name.len() as u64)
            && owner.try_lock().is_ok()
            && (&mut owner).take(64).read_to_end(&mut marker).is_ok()
            && marker == name.as_encoded_bytes()
        {
            #[cfg(windows)]
            drop((dir, owner));
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

#[cfg(test)]
#[test]
fn crash_cleanup_keeps_live_sessions_and_saved_photos() {
    #[cfg(unix)]
    let parent = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(windows)]
    let parent = tempfile::tempdir().unwrap();
    let (lease, crashed) = scratch_in(parent.path()).unwrap();
    let (_live, active) = scratch_in(parent.path()).unwrap();
    let unmarked = parent.path().join("fuigo-1234567890");
    std::fs::create_dir(&unmarked).unwrap();
    let saved = parent.path().join("images/screen");
    std::fs::create_dir_all(&saved).unwrap();
    let abandoned = crashed.keep();
    for dir in [saved.as_path(), &abandoned, active.path()] {
        std::fs::create_dir(dir.join("profile")).unwrap();
        std::fs::write(dir.join("capture.png"), b"picture").unwrap();
    }
    // Another test's starting program may briefly share the open file.
    lease.unlock().unwrap();
    cleanup_in(parent.path());
    assert!(!abandoned.exists());
    assert!(active.path().join("profile").exists());
    assert!(unmarked.is_dir());
    assert_eq!(
        std::fs::read(saved.join("capture.png")).unwrap(),
        b"picture"
    );
}

#[cfg(all(test, unix))]
#[test]
fn a_long_unicode_temp_path_still_allows_the_driver_to_bind() {
    let parent = tempfile::tempdir().unwrap();
    let long = parent.path().join("界".repeat(36));
    std::fs::create_dir(&long).unwrap();
    let (_owner, dir) = scratch_in(&long).unwrap();
    let root = dir.path();
    let socket = root.join(root.file_name().unwrap()).with_extension("sock");
    std::os::unix::net::UnixListener::bind(socket).unwrap();
}

#[cfg(test)]
#[test]
fn desktop_scratch_lives_with_the_screen_lock() {
    const TEST: &str = "lock::desktop_scratch_lives_with_the_screen_lock";
    if std::env::var_os("FUIGO_DESKTOP_SCRATCH_TEST").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST])
            .env("FUIGO_DESKTOP_SCRATCH_TEST", "1")
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(42));
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let lock = ScreenLock::take_at(home.path(), false).unwrap();
    let (_, path) = crate::install::desktop_env()
        .into_iter()
        .find(|(k, _)| *k == "CUA_DRIVER_RS_HOME")
        .unwrap();
    let root = Path::new(&path);
    assert!(root.join(OWNER).is_file());
    drop(lock);
    assert!(!root.exists());
    drop(home);
    std::process::exit(42);
}

#[derive(Debug)]
pub struct ScreenLock {
    guard: Arc<Guard>,
}

// A dropped session finishes Stop on its own task, which must keep the same lock alive.
static ACTIVE: Mutex<Weak<Guard>> = Mutex::new(Weak::new());
static UNFINISHED: Mutex<Option<ScreenLock>> = Mutex::new(None);

#[derive(Debug)]
struct Guard {
    scratch: (File, tempfile::TempDir),
    pending: PathBuf,
    #[cfg_attr(windows, allow(dead_code, reason = "Closing the file frees the lock"))]
    file: File,
}

#[cfg(unix)]
impl Drop for Guard {
    fn drop(&mut self) {
        // A program being started right now briefly shares the open file; closing ours alone would leave it locked.
        let _ = self.file.unlock();
    }
}

#[derive(Debug)]
pub enum Taken {
    Unfinished,
    Held { by: Option<String> },
    Refused(String),
}

impl From<io::Error> for Taken {
    fn from(error: io::Error) -> Self {
        Self::Refused(format!("Cannot lock the screen: {error}"))
    }
}

fn system_home() -> Result<PathBuf, Taken> {
    #[cfg(unix)]
    let home = nix::unistd::User::from_uid(getuid())
        .map_err(io::Error::from)?
        .map(|u| u.dir);
    #[cfg(windows)]
    #[allow(
        clippy::disallowed_methods,
        reason = "The shared lock requires the system profile, ignoring USERPROFILE"
    )]
    let home = dirs::home_dir();
    home.filter(|p| p.is_absolute())
        .ok_or_else(|| Taken::Refused("Cannot find the system home for the screen lock".into()))
}

fn local(path: &Path) -> Result<(), Taken> {
    (!fuigo_sqlite_journal::is_network_fs(path))
        .then_some(())
        .ok_or_else(|| {
            Taken::Refused("Screen control cannot lock a home on a network drive".into())
        })
}

impl ScreenLock {
    pub fn take() -> Result<Self, Taken> {
        Self::take_at(&system_home()?, false)
    }

    pub fn take_confirmed() -> Result<Self, Taken> {
        Self::take_at(&system_home()?, true)
    }

    fn take_at(home: &Path, confirmed: bool) -> Result<Self, Taken> {
        let mut held = UNFINISHED.lock().unwrap();
        if let Some(lock) = held.as_ref() {
            if !confirmed {
                return Err(Taken::Unfinished);
            }
            std::fs::remove_dir(&lock.guard.pending)?;
            return Ok(held.take().unwrap());
        }
        drop(held);
        let guard = Self::take_with(home, || confirmed)?;
        *ACTIVE.lock().unwrap() = Arc::downgrade(&guard);
        Ok(Self { guard })
    }

    pub(super) fn scratch_path() -> Option<PathBuf> {
        let guard = ACTIVE.lock().unwrap().upgrade()?;
        Some(guard.scratch.1.path().to_owned())
    }

    pub fn scratch_dir(&self) -> &Path {
        self.guard.scratch.1.path()
    }

    pub(super) fn watch_input(isolated: bool) -> io::Result<Option<Self>> {
        let Some(guard) = ACTIVE.lock().unwrap().upgrade() else {
            return Ok(None);
        };
        if !isolated {
            std::fs::create_dir(&guard.pending)?;
        }
        Ok(Some(Self { guard }))
    }

    pub(super) fn finish(self, free: bool) -> bool {
        if free && std::fs::remove_dir(&self.guard.pending).is_ok() {
            return true;
        }
        *UNFINISHED.lock().unwrap() = Some(self);
        false
    }

    #[cfg(test)]
    fn take_in(home: &Path) -> Result<Arc<Guard>, Taken> {
        Self::take_with(home, || false)
    }

    fn take_with(home: &Path, confirmed: impl FnOnce() -> bool) -> Result<Arc<Guard>, Taken> {
        local(home)?;
        let mut path = home.to_path_buf();
        #[cfg(unix)]
        let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        #[cfg(unix)]
        let mut dir =
            fcntl::openat(fcntl::AT_FDCWD, home, flags, Mode::empty()).map_err(io::Error::from)?;
        #[cfg(windows)]
        let mut parents = vec![open_dir(home)?];
        for name in Path::new(DIRECTORY) {
            path.push(name);
            match fuigo_secrets::owner_only::create_owner_only_dir(&path) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
                _ => {}
            }
            #[cfg(unix)]
            {
                dir = fcntl::openat(&dir, name, flags, Mode::empty()).map_err(io::Error::from)?;
            }
            #[cfg(windows)]
            parents.push(open_dir(&path)?);
            local(&path)?;
        }
        let info = path.join("info.json");
        #[cfg(unix)]
        let lock = acquire(File::from(dir), &path)?;
        #[cfg(windows)]
        let lock = acquire(&path)?;
        // Built at once, so a refusal below also releases the lock.
        let guard = Guard {
            file: lock.ok_or_else(|| Taken::Held { by: holder(&info) })?,
            scratch: scratch()?,
            pending: path.join("fuigo-input-pending"),
        };
        if info.is_symlink() {
            return Err(Taken::Refused(
                "Invalid screen lock information file".into(),
            ));
        }
        match guard.pending.symlink_metadata() {
            Ok(_) => {
                if !confirmed() {
                    return Err(Taken::Unfinished);
                }
                std::fs::remove_dir(&guard.pending)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let record = json!({
            "protocol": 1, "product": "fuigo", "pid": std::process::id(),
            "started_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        });
        fuigo_config::fs_atomic::write_atomically(&info, &record.to_string(), Some(0o600))?;
        Ok(Arc::new(guard))
    }
}

fn holder(path: &Path) -> Option<String> {
    let mut options = File::options();
    #[cfg(unix)]
    options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    #[cfg(windows)]
    options.custom_flags(win::FILE_FLAG_OPEN_REPARSE_POINT.0);
    let file = options.read(true).open(path).ok()?;
    file.metadata()
        .ok()
        .filter(|m| m.is_file() && m.len() <= 4096)?;
    let info: Value = serde_json::from_reader(file.take(4096)).ok()?;
    let pid = u32::try_from(info["pid"].as_u64()?).ok()?;
    let product = info["product"].as_str()?;
    (pid > 0
        && pid <= i32::MAX as u32
        && fuigo_shell_base::util::is_process_alive(pid)
        && !product.is_empty()
        && product.len() <= 64
        && !product.contains(char::is_control))
    .then(|| product.to_owned())
}

#[cfg(unix)]
fn acquire(dir: File, path: &Path) -> Result<Option<File>, Taken> {
    use std::fs::TryLockError;
    let meta = dir.metadata()?;
    if meta.uid() != getuid().as_raw() || meta.mode() & 0o777 != 0o700 {
        return Err(Taken::Refused(
            "The screen lock folder must be private (0700)".into(),
        ));
    }
    let flags =
        OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let fd = fcntl::openat(&dir, "lock", flags, Mode::from_bits_truncate(0o600))
        .map_err(io::Error::from)?;
    let file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Taken::Refused("Invalid screen lock file".into()));
    }
    local(&path.join("lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

#[cfg(windows)]
fn open_dir(path: &Path) -> io::Result<File> {
    // Deny delete sharing so no checked directory can be replaced during acquisition.
    let flags = win::FILE_FLAG_BACKUP_SEMANTICS | win::FILE_FLAG_OPEN_REPARSE_POINT;
    let dir = File::options()
        .read(true)
        .share_mode(3)
        .custom_flags(flags.0)
        .open(path)?;
    let meta = dir.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & win::FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::other("Invalid screen lock folder"));
    }
    Ok(dir)
}

#[cfg(windows)]
fn acquire(path: &Path) -> Result<Option<File>, Taken> {
    use std::os::windows::io::AsRawHandle as _;
    const SHARING_VIOLATION: i32 = 32;
    let mut options = File::options();
    options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(win::FILE_FLAG_OPEN_REPARSE_POINT.0);
    let lock = path.join("lock");
    for delay in [0, 100, 150, 200, 300] {
        std::thread::sleep(std::time::Duration::from_millis(delay));
        let file = match options.open(&lock) {
            Err(e) if e.raw_os_error() == Some(SHARING_VIOLATION) => continue,
            result => result?,
        };
        let mut info = win::BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the open file outlives the call and info is writable.
        unsafe { win::GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
            .map_err(io::Error::other)?;
        let invalid = win::FILE_ATTRIBUTE_DIRECTORY | win::FILE_ATTRIBUTE_REPARSE_POINT;
        if info.nNumberOfLinks != 1 || info.dwFileAttributes & invalid.0 != 0 {
            return Err(Taken::Refused("Invalid screen lock file".into()));
        }
        return Ok(Some(file));
    }
    Ok(None)
}

#[cfg(test)]
#[path = "lock_tests.rs"]
mod tests;
