use std::{future::Future, io, path::Path, time::Duration};

use tokio::{fs, time::sleep};

use crate::computer::types::{AsyncFileSystem, ComputerError};
use crate::notification::types::FileIdentity;

/// Creates a local FS access which allows writing and reading from the local files
pub struct LocalFs;

// Keep the window short: these retries absorb brief Windows editor/indexer/AV
// races without hiding persistent locks, ACL failures, or sandbox denials.
const WRITE_RETRY_DELAYS: &[Duration] = &[
    Duration::from_millis(25),
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
];
#[cfg(any(windows, test))]
const WINDOWS_ERROR_SHARING_VIOLATION: i32 = 32;
#[cfg(any(windows, test))]
const WINDOWS_ERROR_LOCK_VIOLATION: i32 = 33;

/// Check if an IO error is a permission denial (EACCES or EPERM),
/// which indicates a sandbox violation.
fn is_permission_error(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::PermissionDenied)
}

#[cfg(any(windows, test))]
fn is_windows_transient_write_lock_raw_os_error(raw_os_error: Option<i32>) -> bool {
    matches!(
        raw_os_error,
        Some(WINDOWS_ERROR_SHARING_VIOLATION | WINDOWS_ERROR_LOCK_VIOLATION)
    )
}

fn is_transient_write_lock_error(e: &io::Error) -> bool {
    #[cfg(windows)]
    {
        is_windows_transient_write_lock_raw_os_error(e.raw_os_error())
    }

    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

#[cfg(test)]
fn is_test_transient_write_lock_error(e: &io::Error) -> bool {
    is_windows_transient_write_lock_raw_os_error(e.raw_os_error())
}

/// Replace the file's contents without ever exposing a truncated one: the new bytes go to a temp file beside it, which
/// is renamed over the target only once written. A write that fails (disk full, size limit, permission) leaves the previous
/// file exactly as it was. Symlinks are written through and the existing mode is kept (see `fuigo_config::write_through`).
/// Returns what the write left at the path (R-45 (c)), taken from the write itself: the temp renamed into place, looked
/// at before the rename, so a command that swaps the path after the write can never match it.
#[allow(
    clippy::disallowed_methods,
    reason = "file tool replace of a model/user-chosen path (user content, design F5 5.6); not a session-folder write by Fuigo"
)]
async fn replace_file(path: &Path, data: &[u8]) -> io::Result<Option<FileIdentity>> {
    let owned = path.to_path_buf();
    let data = data.to_vec();
    let written = tokio::task::spawn_blocking(move || {
        // Whether the path is a link the write goes through, as `FileIdentity::of` reports it.
        let link = owned
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink());
        let target = fuigo_config::write_through::resolve_write_target(&owned)?;
        crate::computer::guarded_fs::check_resolved(&target, true)?;
        fuigo_sandbox::write_limited(target, |target| {
            let staged = fuigo_config::write_through::stage_file_at_target(
                target,
                &data,
                fuigo_config::write_through::NewFileMode::Default,
            )?;
            let identity = staged.temp_path().and_then(|tmp| temp_identity(tmp, link));
            staged.commit()?;
            // A FIFO or device is written in place (no staged file), so the write cannot tell what it left: unavailable,
            // and a rewind restores it as 1.0.50 did (R-65 (3)), never from a look at the path after the write.
            Ok(Some(identity.unwrap_or(FileIdentity::Unavailable)))
        })
    })
    .await
    .map_err(io::Error::other)?;
    #[cfg(test)]
    run_after_write(path);
    written
}

/// The identity of the staged temp `tmp` (not following a link), as the path will hold it once renamed.
#[cfg(unix)]
fn temp_identity(tmp: &Path, link: bool) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt as _;
    let m = tmp.symlink_metadata().ok()?;
    Some(FileIdentity::Object {
        dev: m.dev(),
        ino: m.ino(),
        link,
    })
}

#[cfg(not(unix))]
fn temp_identity(_tmp: &Path, _link: bool) -> Option<FileIdentity> {
    None
}

#[cfg(test)]
type AfterWrite = (std::path::PathBuf, fn(&Path));
/// Test hook (R-45 (c)): run right after a write to its path lands, as a command racing the file tool would.
#[cfg(test)]
pub(crate) static AFTER_WRITE: std::sync::Mutex<Vec<AfterWrite>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
fn run_after_write(path: &Path) {
    let hook = AFTER_WRITE
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _)| p == path)
        .map(|(_, f)| *f);
    if let Some(hook) = hook {
        hook(path);
    }
}

async fn write_file_with_transient_lock_retries(
    path: &Path,
    data: &[u8],
) -> io::Result<Option<FileIdentity>> {
    write_file_with_retry_hooks(
        || replace_file(path, data),
        |delay| sleep(delay),
        |retry_count| {
            tracing::debug!(
                path = %path.display(),
                retry_count,
                "file write succeeded after transient lock retries"
            );
        },
        |error, retry_count, delay| {
            tracing::debug!(
                path = %path.display(),
                error = %error,
                retry_count,
                delay_ms = delay.as_millis(),
                "file write hit transient lock; retrying"
            );
        },
        |error, retry_count| {
            tracing::debug!(
                path = %path.display(),
                error = %error,
                retry_count,
                "file write exhausted transient lock retries"
            );
        },
        is_transient_write_lock_error,
    )
    .await
}

async fn write_file_with_retry_hooks<T, W, WFut, S, SFut, Success, Retry, Exhausted, IsRetryable>(
    mut write: W,
    mut sleep_for: S,
    mut on_retry_success: Success,
    mut on_retry: Retry,
    mut on_exhausted: Exhausted,
    is_retryable: IsRetryable,
) -> io::Result<T>
where
    W: FnMut() -> WFut,
    WFut: Future<Output = io::Result<T>>,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
    Success: FnMut(usize),
    Retry: FnMut(&io::Error, usize, Duration),
    Exhausted: FnMut(&io::Error, usize),
    IsRetryable: Fn(&io::Error) -> bool,
{
    let mut retry_count = 0usize;

    loop {
        match write().await {
            Ok(written) => {
                if retry_count > 0 {
                    on_retry_success(retry_count);
                }
                return Ok(written);
            }
            Err(e) if is_retryable(&e) => {
                if retry_count >= WRITE_RETRY_DELAYS.len() {
                    on_exhausted(&e, retry_count);
                    return Err(e);
                }
                let delay = WRITE_RETRY_DELAYS[retry_count];
                retry_count += 1;
                on_retry(&e, retry_count, delay);
                sleep_for(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[async_trait::async_trait]
impl AsyncFileSystem for LocalFs {
    #[tracing::instrument(name = "fs.read_file", skip_all)]
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>, ComputerError> {
        // P166/S12: regular files only, so a FIFO or device path cannot hang or flood a tool read.
        match crate::util::file_reader::read_regular_file(path, None).await {
            Ok(data) => Ok(data),
            Err(e) => {
                if is_permission_error(&e) {
                    fuigo_sandbox::log_violation(&path.display().to_string(), "read");
                }
                Err(e.into())
            }
        }
    }

    fn supports_bounded_read(&self) -> bool {
        true
    }

    #[tracing::instrument(name = "fs.read_file_bounded", skip_all)]
    async fn read_file_bounded(
        &self,
        path: &Path,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ComputerError> {
        crate::util::file_reader::read_regular_file(path, Some(max_bytes))
            .await
            .map_err(|e| {
                if is_permission_error(&e) {
                    fuigo_sandbox::log_violation(&path.display().to_string(), "read");
                }
                ComputerError::from(e)
            })
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), ComputerError> {
        self.write_file_identity(path, data).await.map(drop)
    }

    #[tracing::instrument(name = "fs.write_file", skip_all)]
    #[allow(
        clippy::disallowed_methods,
        reason = "file tool write of a model/user-chosen path (user content); not inside a session folder"
    )]
    async fn write_file_identity(
        &self,
        path: &Path,
        data: &[u8],
    ) -> Result<Option<FileIdentity>, ComputerError> {
        // implicitly creates the missing directories if any
        if let Some(dir) = path.parent()
            && let Err(e) = fs::create_dir_all(dir).await
        {
            if is_permission_error(&e) {
                fuigo_sandbox::log_violation(&dir.display().to_string(), "mkdir");
            }
            return Err(e.into());
        }
        write_file_with_transient_lock_retries(path, data)
            .await
            .map_err(|e| {
                if is_permission_error(&e) {
                    fuigo_sandbox::log_violation(&path.display().to_string(), "write");
                }
                e.into()
            })
    }

    #[tracing::instrument(name = "fs.file_exists", skip_all)]
    async fn file_exists(&self, path: &Path) -> Result<bool, ComputerError> {
        match fs::metadata(path).await {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    #[tracing::instrument(name = "fs.delete_file", skip_all)]
    #[allow(
        clippy::disallowed_methods,
        reason = "file tool write of a model/user-chosen path (user content); not inside a session folder"
    )]
    async fn delete_file(&self, path: &Path) -> Result<(), ComputerError> {
        let target = path.to_path_buf();
        let deleted = tokio::task::spawn_blocking(move || {
            fuigo_sandbox::write_limited(target, std::fs::remove_file)
        })
        .await
        .map_err(io::Error::other)
        .flatten();
        if let Err(e) = deleted {
            if is_permission_error(&e) {
                fuigo_sandbox::log_violation(&path.display().to_string(), "delete");
            }
            return Err(e.into());
        }
        Ok(())
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    /// R-45 (c): with no swap, what the write reports is what the path holds after it (a rewind compares the two): a
    /// new file, a replaced one, and one written through a link (first creating its target, then replacing it).
    #[cfg(unix)]
    #[tokio::test]
    async fn the_written_identity_matches_the_path_after_the_write() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(dir.path().join("target.txt"), dir.path().join("link")).unwrap();
        for name in ["new.txt", "new.txt", "link", "link"] {
            let path = dir.path().join(name);
            let identity = LocalFs.write_file_identity(&path, b"x").await.unwrap();
            assert!(identity.is_some(), "{name}");
            assert_eq!(identity, FileIdentity::of(&path), "{name}");
        }
    }

    /// R-65 (3), Fable R4 L1: a FIFO or device is written in place, with no staged file to look at, so its identity is
    /// unavailable (restored as 1.0.50, listed as not checked), never a look at the path after the write.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_device_written_in_place_reports_no_identity_from_a_later_look() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("null");
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        let identity = LocalFs.write_file_identity(&path, b"x").await.unwrap();
        assert_eq!(identity, Some(FileIdentity::Unavailable));
    }

    /// A write that fails part way leaves the previous contents in place, not an empty or half-written file.
    /// The failure is forced with a 8 byte file-size limit (`RLIMIT_FSIZE`), which makes the write fail with EFBIG after
    /// 8 bytes went out; the limit is process-wide, so the test runs in a process of its own.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn failed_write_keeps_the_previous_contents() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let previous = "previous contents that must survive a failed write";
        std::fs::write(&path, previous).unwrap();
        let limit = libc::rlimit {
            rlim_cur: 8,
            rlim_max: libc::RLIM_INFINITY,
        };
        // SAFETY: plain libc calls in a test process of its own; SIGXFSZ is ignored so the failed write returns EFBIG
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        }
        let outcome = LocalFs
            .write_file(
                &path,
                "replacement contents that are too large to be written".as_bytes(),
            )
            .await;
        assert!(outcome.is_err(), "the write must fail under the size limit");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), previous);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            leftovers,
            vec![std::ffi::OsString::from("notes.txt")],
            "no temp file is left behind"
        );
    }

    /// A successful write replaces the contents and keeps what the file already had: its mode, and the symlink it is reached through.
    #[cfg(unix)]
    #[tokio::test]
    async fn successful_write_keeps_mode_and_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.sh");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o750)).unwrap();
        let link = dir.path().join("link.sh");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        LocalFs.write_file(&link, b"new contents").await.unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new contents");
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn classifies_windows_transient_write_lock_errors() {
        assert!(is_windows_transient_write_lock_raw_os_error(Some(32)));
        assert!(is_windows_transient_write_lock_raw_os_error(Some(33)));
        assert!(!is_windows_transient_write_lock_raw_os_error(Some(5)));
        assert!(!is_windows_transient_write_lock_raw_os_error(None));
    }

    #[cfg(windows)]
    #[test]
    fn classifies_windows_transient_write_lock_io_errors() {
        assert!(is_transient_write_lock_error(
            &io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION,)
        ));
        assert!(is_transient_write_lock_error(
            &io::Error::from_raw_os_error(WINDOWS_ERROR_LOCK_VIOLATION,)
        ));
        assert!(!is_transient_write_lock_error(
            &io::Error::from_raw_os_error(5)
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_does_not_retry_windows_raw_error_numbers() {
        assert!(!is_transient_write_lock_error(
            &io::Error::from_raw_os_error(WINDOWS_ERROR_SHARING_VIOLATION,)
        ));
    }

    #[tokio::test]
    async fn first_attempt_success_does_not_fire_retry_callbacks() {
        let result = write_file_with_retry_hooks(
            || async { Ok(()) },
            |_| async { panic!("should not sleep") },
            |_| panic!("should not fire on_retry_success"),
            |_, _, _| panic!("should not fire on_retry"),
            |_, _| panic!("should not fire on_exhausted"),
            is_test_transient_write_lock_error,
        )
        .await;
        result.unwrap();
    }

    #[tokio::test]
    async fn transient_lock_errors_are_retried_until_success() {
        let attempts = Rc::new(Cell::new(0usize));
        let sleeps = Rc::new(Cell::new(0usize));
        let retry_success_count = Rc::new(Cell::new(0usize));
        let retry_log_count = Rc::new(Cell::new(0usize));

        let result = write_file_with_retry_hooks(
            {
                let attempts = Rc::clone(&attempts);
                move || {
                    let attempts = Rc::clone(&attempts);
                    async move {
                        let next = attempts.get() + 1;
                        attempts.set(next);
                        if next <= 2 {
                            Err(io::Error::from_raw_os_error(
                                WINDOWS_ERROR_SHARING_VIOLATION,
                            ))
                        } else {
                            Ok(())
                        }
                    }
                }
            },
            {
                let sleeps = Rc::clone(&sleeps);
                move |_| {
                    let sleeps = Rc::clone(&sleeps);
                    async move {
                        sleeps.set(sleeps.get() + 1);
                    }
                }
            },
            |count| retry_success_count.set(count),
            |_, _, _| retry_log_count.set(retry_log_count.get() + 1),
            |_, _| panic!("retry budget should not be exhausted"),
            is_test_transient_write_lock_error,
        )
        .await;

        result.unwrap();
        assert_eq!(attempts.get(), 3);
        assert_eq!(sleeps.get(), 2);
        assert_eq!(retry_log_count.get(), 2);
        assert_eq!(retry_success_count.get(), 2);
    }

    #[tokio::test]
    async fn non_transient_errors_are_not_retried() {
        let attempts = Rc::new(Cell::new(0usize));
        let result: io::Result<()> = write_file_with_retry_hooks(
            {
                let attempts = Rc::clone(&attempts);
                move || {
                    let attempts = Rc::clone(&attempts);
                    async move {
                        attempts.set(attempts.get() + 1);
                        Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
                    }
                }
            },
            |_| async {},
            |_| panic!("write did not succeed"),
            |_, _, _| panic!("non-transient errors must not be retried"),
            |_, _| panic!("non-transient errors must not exhaust retry budget"),
            is_test_transient_write_lock_error,
        )
        .await;

        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(attempts.get(), 1);
    }

    #[tokio::test]
    async fn persistent_transient_lock_exhausts_retry_budget() {
        let attempts = Rc::new(Cell::new(0usize));
        let sleeps = Rc::new(Cell::new(0usize));
        let exhausted_count = Rc::new(Cell::new(0usize));

        let result: io::Result<()> = write_file_with_retry_hooks(
            {
                let attempts = Rc::clone(&attempts);
                move || {
                    let attempts = Rc::clone(&attempts);
                    async move {
                        attempts.set(attempts.get() + 1);
                        Err(io::Error::from_raw_os_error(WINDOWS_ERROR_LOCK_VIOLATION))
                    }
                }
            },
            {
                let sleeps = Rc::clone(&sleeps);
                move |_| {
                    let sleeps = Rc::clone(&sleeps);
                    async move {
                        sleeps.set(sleeps.get() + 1);
                    }
                }
            },
            |_| panic!("write did not succeed"),
            |_, _, _| {},
            |_, count| exhausted_count.set(count),
            is_test_transient_write_lock_error,
        )
        .await;

        assert_eq!(
            result.unwrap_err().raw_os_error(),
            Some(WINDOWS_ERROR_LOCK_VIOLATION)
        );
        assert_eq!(attempts.get(), WRITE_RETRY_DELAYS.len() + 1);
        assert_eq!(sleeps.get(), WRITE_RETRY_DELAYS.len());
        assert_eq!(exhausted_count.get(), WRITE_RETRY_DELAYS.len());
    }
}
