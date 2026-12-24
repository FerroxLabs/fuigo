//! Session files readable by their owner only (P120, R113 R3.5).
//!
//! A session file holds the conversation as the model saw it, tool output included. The session directory is created
//! 0700, but a file made inside it with the default mode is 0644 (the umask decides), and one made by an older version
//! or restored from a backup stays that way. Every session file is therefore created 0600 and tightened to 0600 when
//! it is opened for writing.
//!
//! - **Unix**: `mode(0o600)` at creation, so there is no window with a looser mode (a umask can only remove bits), and
//!   an `fchmod` on the opened descriptor when an existing file has any other mode (no path race).
//! - **Windows**: there are no mode bits. The equivalent is an ACL that grants access to the current user only, applied
//!   with `fuigo_secrets::owner_only::set_windows_owner_only_acl` (the ACL that `fuigo-shell-base`'s
//!   `ensure_owner_only_permissions`, the auth store's call, applies). It rewrites the DACL, so it runs at every open
//!   for writing (a cache of protected paths would trust a file replaced since). The Windows branch is not exercised
//!   by the Linux tests.
//!
//! Moved from `fuigo-shell/src/session/storage/owner_only.rs` in 1.0.41 (F5-W). The one change: the Windows branch
//! calls the `fuigo-secrets` ACL directly (with the same "file vanished: nothing to tighten" tolerance) instead of
//! `fuigo-shell-base`, which this leaf crate cannot depend on. The items are `pub` and hidden only while `fuigo-shell`'s
//! call sites still use them through its old module path; once they write through [`crate::SessionWriter`] (F5-C) this
//! module becomes private to the crate, as the design requires.
#![allow(
    clippy::disallowed_methods,
    reason = "the choke point: owner-only open/create/write/copy used by the writer and its lock (design F5 5.1)"
)]

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Make `options` create a file 0600 (Unix); a no-op elsewhere.
pub fn owner_only(options: &mut OpenOptions) -> &mut OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        // O_NOFOLLOW: a link planted at a session file's name is refused (ELOOP), never followed to its target
        // (audit S12-F7). Only the final component; the session folder itself may live behind a link.
        // O_NONBLOCK: opening a FIFO planted at the name fails (ENXIO) instead of waiting for a reader; on a regular
        // file it changes nothing (review L18).
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_OPEN_REPARSE_POINT: open a planted link itself instead of following it; `open` then refuses it
        // (a link is not `is_file`).
        options.custom_flags(0x0020_0000);
    }
    options
}

/// Tighten an already opened session file to owner-only. Call after every open for writing.
///
/// Best effort, never fatal (P134, row 122): 1.0.20 never changed a session file's mode, so a filesystem that has no
/// Unix modes (vfat, exFAT, some FUSE and SMB mounts: `fchmod` answers EPERM, ENOTSUP or EINVAL) must not stop a
/// session from being saved. The file is still CREATED 0600 where the OS honours that; a failed tightening is logged
/// once per process and the write goes on.
pub fn tighten(file: &File, path: &Path) -> io::Result<()> {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    tighten_with(file, path, platform_tighten, &WARNED, |path, error| {
        tracing::warn!(
            path = %path.display(),
            error = %error,
            "session file: could not restrict it to owner-only (a filesystem without Unix permissions?); continuing unprotected"
        );
    });
    Ok(())
}

/// [`tighten`] with the platform call, the warn-once flag and the warning injected. A failure is reported through
/// `warn` the first time `warned` is clear and swallowed every time.
fn tighten_with(
    file: &File,
    path: &Path,
    chmod: impl FnOnce(&File, &Path) -> io::Result<()>,
    warned: &std::sync::atomic::AtomicBool,
    warn: impl FnOnce(&Path, &io::Error),
) {
    if let Err(error) = chmod(file, path)
        && !warned.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        warn(path, &error);
    }
}

fn platform_tighten(file: &File, path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = path;
        #[cfg(all(test, unix))]
        if test_seam::fail_chmod() {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let metadata = file.metadata()?;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        // Applied at every open for writing, never cached: a cached path would trust a file that was replaced since.
        // (The DACL rewrite is a few system calls; the cost on a streaming session is not measured on Windows.)
        let _ = file;
        match fuigo_secrets::owner_only::set_windows_owner_only_acl(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, path);
        Ok(())
    }
}

/// Test seam: make the platform tightening fail on THIS thread, as `fchmod` does on a filesystem without modes.
#[cfg(all(test, unix))]
pub(crate) mod test_seam {
    use std::cell::Cell;
    thread_local! { static FAIL: Cell<bool> = const { Cell::new(false) }; }
    pub(crate) fn fail_chmod() -> bool {
        FAIL.with(Cell::get)
    }
    /// Fail the tightening on this thread until the guard drops.
    pub(crate) struct FailChmod;
    impl FailChmod {
        pub(crate) fn new() -> Self {
            FAIL.with(|f| f.set(true));
            Self
        }
    }
    impl Drop for FailChmod {
        fn drop(&mut self) {
            FAIL.with(|f| f.set(false));
        }
    }
}

/// Open `path` with `options` (0600 on creation) and tighten it.
pub fn open(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    let file = owner_only(options).open(path)?;
    // Only a regular file is ours to write and tighten (a FIFO or device planted at the name is refused).
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    // A regular file that still carries a reparse tag (a deduplicated file, say) is not a link: reopen it without
    // the flag, so the filter that supplies its contents is not bypassed.
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            options.custom_flags(0).open(path)?
        } else {
            file
        }
    };
    tighten(&file, path)?;
    Ok(file)
}

/// `File::create` for a session file.
pub fn create(path: &Path) -> io::Result<File> {
    open(
        OpenOptions::new().write(true).create(true).truncate(true),
        path,
    )
}

/// `std::fs::write` for a session file.
pub fn write(path: &Path, bytes: impl AsRef<[u8]>) -> io::Result<()> {
    use std::io::Write as _;
    create(path)?.write_all(bytes.as_ref())
}

/// `std::fs::copy` for a session file: the copy is created owner-only whatever the mode of the source.
pub fn copy(src: &Path, dst: &Path) -> io::Result<u64> {
    let mut source = File::open(src)?;
    let mut target = create(dst)?;
    io::copy(&mut source, &mut target)
}

/// [`copy`] on the blocking pool.
pub async fn copy_async(src: &Path, dst: &Path) -> io::Result<u64> {
    let (src, dst) = (src.to_path_buf(), dst.to_path_buf());
    tokio::task::spawn_blocking(move || copy(&src, &dst))
        .await
        .map_err(io::Error::other)?
}

/// `tokio::fs::write` for a session file.
pub async fn write_async(
    path: impl AsRef<Path>,
    bytes: impl AsRef<[u8]> + Send + 'static,
) -> io::Result<()> {
    let path = path.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || write(&path, bytes))
        .await
        .map_err(io::Error::other)?
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The file is BORN 0600: no window between creation and the tightening, whatever the umask.
    #[test]
    fn p120_a_new_file_is_born_owner_only_even_with_a_zero_umask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("born");
        // SAFETY: umask only changes the process's default creation mask; restored below.
        let previous = unsafe { libc::umask(0) };
        let created = owner_only(OpenOptions::new().write(true).create_new(true)).open(&path);
        unsafe { libc::umask(previous) };
        created.unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn p120_copy_makes_an_owner_only_copy_of_a_loose_file() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        std::fs::write(&src, b"content").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(copy(&src, &dst).unwrap(), 7);
        assert_eq!(std::fs::read(&dst).unwrap(), b"content");
        assert_eq!(
            std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn p134_a_failed_tightening_is_warned_once_and_never_fails_the_open() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let file = std::fs::File::create(&path).unwrap();
        let (warned, warnings) = (AtomicBool::new(false), AtomicUsize::new(0));
        for kind in [libc::EPERM, libc::ENOTSUP, libc::EINVAL, libc::EIO] {
            tighten_with(
                &file,
                &path,
                |_, _| Err(io::Error::from_raw_os_error(kind)),
                &warned,
                |_, _| {
                    warnings.fetch_add(1, Ordering::SeqCst);
                },
            );
        }
        assert_eq!(
            warnings.load(Ordering::SeqCst),
            1,
            "one warning for the process, not one per open"
        );
    }

    /// Review L18: a FIFO planted at a session file's name is refused without blocking the open on a reader.
    #[test]
    fn l18_opening_a_fifo_for_writing_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("updates.jsonl");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let target = fifo.clone();
        std::thread::spawn(move || {
            let _ =
                tx.send(open(OpenOptions::new().append(true).create(true), &target).map(|_| ()));
        });
        let outcome = rx.recv_timeout(std::time::Duration::from_secs(5));
        // Free a blocked open so the test thread does not outlive the test.
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo);
        let result = outcome.expect("the open must not wait for a reader");
        assert!(result.is_err(), "a FIFO is not a session file");
    }

    #[test]
    fn p134_open_and_write_succeed_when_fchmod_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.jsonl");
        let _fail = test_seam::FailChmod::new();
        let mut file = open(
            OpenOptions::new().read(true).create(true).append(true),
            &path,
        )
        .expect("a refused fchmod must not fail the open");
        io::Write::write_all(&mut file, b"{}\n").unwrap();
        write(&dir.path().join("w"), b"x").expect("write");
        create(&dir.path().join("c")).expect("create");
        copy(&path, &dir.path().join("copy")).expect("copy");
        assert_eq!(std::fs::read(&path).unwrap(), b"{}\n");
    }
}

/// Windows counterpart of the Unix `O_NOFOLLOW` refusal. Not exercised by the Linux tests and unproven until the
/// Windows CI leg runs it; it needs symlink privilege and returns early without it.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create files in test-owned temp dirs"
)]
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn an_append_through_a_planted_link_is_refused_and_the_target_is_untouched() {
        let dir = tempfile::tempdir().expect("dir");
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"keep").expect("target");
        let link = dir.path().join("updates.jsonl");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            return; // no symlink privilege on this runner
        }
        let result = open(OpenOptions::new().create(true).append(true), &link);
        assert!(result.is_err(), "a planted link must be refused");
        assert_eq!(std::fs::read(&target).expect("read"), b"keep");
    }
}
