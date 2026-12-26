//! Puts a rejected file's content in place and tells the rewind records, so a
//! later rewind takes the reject for Fuigo's own change.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fuigo_hunk_tracker::{RejectWrite, RejectWriter};

use super::file_state::{FileIdentity, FileStateTracker, RewindPoint};

/// The writer a session's hunk tracker rejects through. `cwd` is asked at each
/// write; `persist` gets the row to append to the saved rewind points when the
/// file belongs to a prompt that is already saved.
pub fn reject_writer(
    cwd: impl Fn() -> PathBuf + Send + Sync + 'static,
    tracker: Arc<FileStateTracker>,
    persist: impl Fn(RewindPoint) + Send + Sync + 'static,
) -> RejectWriter {
    let persist = Arc::new(persist);
    RejectWriter::new(move |write: RejectWrite| {
        let (cwd, tracker, persist) = (cwd(), tracker.clone(), persist.clone());
        async move {
            let found = FileIdentity::of(&write.path);
            let Some(identity) = place_checked(
                write.path.clone(),
                write.expected.clone(),
                write.new.clone().map(String::into_bytes),
            )
            .await?
            else {
                return Ok(false);
            };
            for row in tracker
                .record_reject_write(&cwd, &write, found, identity)
                .await
            {
                persist(row);
            }
            Ok(true)
        }
    })
}

/// Replace `path` with `new` (`None` deletes it) only while it holds
/// `expected` (`None` = no file); `Ok(None)` = it does not, nothing changed.
///
/// The new content is staged beside the file and renamed over it, so mode and
/// owner are kept. Never writes through a link at `path` itself.
pub async fn place_checked(
    path: PathBuf,
    expected: Option<Vec<u8>>,
    new: Option<Vec<u8>>,
) -> io::Result<Option<FileIdentity>> {
    tokio::task::spawn_blocking(move || place(&path, expected.as_deref(), new.as_deref()))
        .await
        .map_err(io::Error::other)?
}

#[allow(
    clippy::disallowed_methods,
    reason = "a reject changes a file in the user's project, as the file tool wrote it; not a session-folder write"
)]
fn place(
    path: &Path,
    expected: Option<&[u8]>,
    new: Option<&[u8]>,
) -> io::Result<Option<FileIdentity>> {
    if read_regular(path)?.as_deref() != expected {
        return Ok(None);
    }
    let Some(new) = new else {
        if expected.is_some() {
            std::fs::remove_file(path)?;
        }
        return Ok(Some(FileIdentity::deleted()));
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let staged = fuigo_config::write_through::stage_file_atomically_with(
        path,
        new,
        fuigo_config::write_through::NewFileMode::Default,
    )?;
    let Some(temp) = staged.temp_path() else {
        return Err(io::Error::other("not a regular file; not changed"));
    };
    let identity = FileIdentity::of(temp).unwrap_or(FileIdentity::Unavailable);
    if read_regular(path)?.as_deref() != expected {
        return Ok(None);
    }
    staged.commit()?;
    Ok(Some(identity))
}

/// The file's bytes (`None` when absent). A link, folder, pipe or device is an
/// error: reading a pipe would block.
#[allow(
    clippy::disallowed_methods,
    reason = "reads a file in the user's project; not a session-folder read"
)]
fn read_regular(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(io::Error::other("the path is a symbolic link; not changed"))
        }
        Ok(meta) if !meta.is_file() => Err(io::Error::other("not a regular file; not changed")),
        Ok(_) => std::fs::read(path).map(Some),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "test files in a temp folder")]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reject_place_writes_only_what_was_expected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "user").unwrap();
        let placed = place_checked(path.clone(), Some(b"agent".to_vec()), Some(b"x".to_vec()));
        assert_eq!(placed.await.unwrap(), None);
        let deleted = place_checked(path.clone(), Some(b"agent".to_vec()), None);
        assert_eq!(deleted.await.unwrap(), None);
        assert_eq!(std::fs::read(&path).unwrap(), b"user");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "no temp");
    }

    #[tokio::test]
    async fn reject_place_restores_a_deleted_file_and_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/a.txt");
        let id = place_checked(path.clone(), None, Some(b"back".to_vec()));
        assert_eq!(id.await.unwrap(), FileIdentity::of(&path));
        assert_eq!(std::fs::read(&path).unwrap(), b"back");
        let gone = place_checked(path.clone(), Some(b"back".to_vec()), None);
        assert_eq!(gone.await.unwrap(), Some(FileIdentity::deleted()));
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reject_place_keeps_the_exec_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.sh");
        std::fs::write(&path, "agent").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let id = place_checked(
            path.clone(),
            Some(b"agent".to_vec()),
            Some(b"base".to_vec()),
        );
        assert_eq!(id.await.unwrap(), FileIdentity::of(&path));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reject_place_refuses_links_and_pipes_but_follows_a_linked_folder() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("a.txt"), "agent").unwrap();

        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(real.join("a.txt"), &link).unwrap();
        let through = place_checked(link, Some(b"agent".to_vec()), Some(b"x".to_vec()));
        assert!(through.await.is_err());
        assert_eq!(std::fs::read(real.join("a.txt")).unwrap(), b"agent");

        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let to_pipe = place_checked(pipe, None, Some(b"x".to_vec()));
        assert!(to_pipe.await.is_err());

        let folder = dir.path().join("folder");
        std::os::unix::fs::symlink(&real, &folder).unwrap();
        let placed = place_checked(
            folder.join("a.txt"),
            Some(b"agent".to_vec()),
            Some(b"base".to_vec()),
        );
        assert!(placed.await.unwrap().is_some());
        assert_eq!(std::fs::read(real.join("a.txt")).unwrap(), b"base");
    }
}
