use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use fuigo_secrets::owner_only::{create_owner_only_dir, restrict_to_owner};

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) enum WriteFault {
    Rename,
    DirectorySync,
}

#[cfg(test)]
thread_local! {
    pub(super) static WRITE_FAULT: std::cell::Cell<Option<WriteFault>> = const { std::cell::Cell::new(None) };
}

fn unsafe_store() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Remote store is not owner-only",
    )
}

pub(super) fn check_directory(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(unsafe_store());
    }
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(unsafe_store());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
            return Err(unsafe_store());
        }
    }
    #[cfg(windows)]
    {
        use fuigo_win_acl::{locator_dacl_ok, locator_owner_ok, owner_and_dacl, token_elevated};
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        use std::os::windows::io::AsRawHandle as _;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(unsafe_store());
        }
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(0x0200_0000 | 0x0020_0000)
            .open(path)?;
        let ours = fuigo_win_acl::our_sid().map_err(|_| unsafe_store())?;
        let (owner, dacl) = owner_and_dacl(windows::Win32::Foundation::HANDLE(dir.as_raw_handle()))
            .map_err(|_| unsafe_store())?;
        if !locator_owner_ok(&owner, ours, token_elevated()) || !locator_dacl_ok(&dacl, ours) {
            return Err(unsafe_store());
        }
    }
    Ok(())
}

#[allow(
    clippy::disallowed_methods,
    reason = "owner-only Remote state outside sessions and logs"
)]
pub(super) fn prepare_directory(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(unsafe_store());
    }
    match create_owner_only_dir(path) {
        // A setgid parent makes the new folder 02700; only a folder created here is narrowed, never through a link.
        #[cfg(unix)]
        Ok(()) => {
            use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(path)?
                .set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(not(unix))]
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    check_directory(path)
}

#[allow(
    clippy::disallowed_methods,
    reason = "owner-only Remote state outside sessions and logs"
)]
fn open(path: &Path, write: bool, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(write).create_new(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    options.open(path)
}

fn check_file(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(unsafe_store());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        // SAFETY: geteuid has no preconditions.
        if meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o7777 != 0o600
            || meta.nlink() != 1
        {
            return Err(unsafe_store());
        }
    }
    #[cfg(windows)]
    fuigo_win_acl::check_owner_only_file(file).map_err(|_| unsafe_store())?;
    Ok(())
}

pub(super) fn read_file(root: &Path, name: &str) -> io::Result<File> {
    let mut tries = 0;
    loop {
        check_directory(root)?;
        let file = open(&root.join(name), false, false)?;
        match check_file(&file) {
            Ok(()) => return Ok(file),
            // Another Fuigo is replacing the file: open the new one, which has its name a moment later.
            Err(_) if tries < 50 && was_replaced(&file) => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(error) => return Err(error),
        }
    }
}

/// The open file has no name left.
fn was_replaced(file: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        file.metadata().is_ok_and(|meta| meta.nlink() == 0)
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        false
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "devices.lock and credentials.lock live under FUIGO_HOME outside session folders"
)]
pub(super) fn open_lock(root: &Path, name: &str) -> io::Result<File> {
    prepare_directory(root)?;
    let path = root.join(name);
    let file = match open(&path, true, true) {
        Ok(file) => {
            restrict_to_owner(&path)?;
            file
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open(&path, true, false)?,
        Err(error) => return Err(error),
    };
    check_file(&file)?;
    Ok(file)
}

/// A Linux-sandboxed command can read, and so `flock`, this file: wait a bounded time, never forever.
pub(super) fn lock(root: &Path, name: &str) -> io::Result<File> {
    let file = open_lock(root, name)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let contention = fs2::lock_contended_error().raw_os_error();
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error)
                if error.raw_os_error() == contention && std::time::Instant::now() < deadline => {}
            Err(error) => return Err(error),
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// [`lock`] for async callers: the same bounded wait, sleeping on the timer instead of the runtime thread.
pub(super) async fn lock_async(root: &Path, name: &str) -> io::Result<File> {
    let file = open_lock(root, name)?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let contention = fs2::lock_contended_error().raw_os_error();
    loop {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error)
                if error.raw_os_error() == contention && tokio::time::Instant::now() < deadline => {
            }
            Err(error) => return Err(error),
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "owner-only Remote state outside sessions and logs"
)]
pub(super) fn replace(
    root: &Path,
    name: &str,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    match read_file(root, name) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => check_directory(root)?,
        Err(error) => return Err(error),
    }
    // at-rest: outside-roots Remote pairing and login stores under FUIGO_HOME
    let mut temp = tempfile::NamedTempFile::new_in(root)?;
    restrict_to_owner(temp.path())?;
    write(temp.as_file_mut())?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    #[cfg(test)]
    let fault = WRITE_FAULT.take();
    #[cfg(test)]
    if matches!(fault, Some(WriteFault::Rename)) {
        return Err(io::Error::other("injected replace failure"));
    }
    temp.persist(root.join(name))?;
    #[cfg(test)]
    if matches!(fault, Some(WriteFault::DirectorySync)) {
        return Err(io::Error::other("injected directory sync failure"));
    }
    sync_directory(root)
}

/// Remove a damaged record without reading it. A linked store folder is unlinked itself, never followed.
#[allow(
    clippy::disallowed_methods,
    reason = "owner-only Remote state outside sessions and logs"
)]
pub(super) fn remove(root: &Path, name: &str) -> io::Result<()> {
    let target = match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => root.join(name),
        Ok(_) => root.to_path_buf(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    match std::fs::remove_file(target) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

pub(super) fn sync_directory(root: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(root)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = root;
    Ok(())
}
