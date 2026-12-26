//! The file tools' side of the sandbox. They run inside Fuigo, not in a command, so a file whose protecting mount was
//! dropped (it was replaced outside the sandbox) is refused here, by path.
use std::path::Path;
use std::sync::Arc;

use crate::computer::types::{AsyncFileSystem, ComputerError};
use crate::notification::types::FileIdentity;

/// `inner`, refusing what the sandbox protects. Unsandboxed sessions get `inner` itself.
pub(crate) fn guard(inner: Arc<dyn AsyncFileSystem>) -> Arc<dyn AsyncFileSystem> {
    if fuigo_sandbox::watches_files() {
        Arc::new(GuardedFs(inner))
    } else {
        inner
    }
}

struct GuardedFs(Arc<dyn AsyncFileSystem>);

fn check(path: &Path, write: bool) -> Result<(), ComputerError> {
    let Some(why) = fuigo_sandbox::file_tool_refusal(path, write) else {
        return Ok(());
    };
    fuigo_sandbox::log_violation(
        &path.display().to_string(),
        if write { "write" } else { "read" },
    );
    Err(ComputerError::io_with_kind(
        format!("Permission denied: {why}"),
        std::io::ErrorKind::PermissionDenied,
    ))
}

/// The local file system's own check of the file it is about to use, by the name it resolved to: the name [`GuardedFs`]
/// checked can lead to another file by now.
pub(crate) fn check_resolved(path: &Path, write: bool) -> std::io::Result<()> {
    if fuigo_sandbox::watches_files()
        && let Some(why) = fuigo_sandbox::file_tool_refusal(path, write)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("Permission denied: {why}"),
        ));
    }
    Ok(())
}

#[async_trait::async_trait]
impl AsyncFileSystem for GuardedFs {
    async fn read_file(&self, path: &Path) -> Result<Vec<u8>, ComputerError> {
        check(path, false)?;
        self.0.read_file(path).await
    }

    fn supports_bounded_read(&self) -> bool {
        self.0.supports_bounded_read()
    }

    async fn read_file_bounded(
        &self,
        path: &Path,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ComputerError> {
        check(path, false)?;
        self.0.read_file_bounded(path, max_bytes).await
    }

    fn check_direct_read(&self, path: &Path) -> Result<(), ComputerError> {
        check(path, false)
    }

    async fn write_file(&self, path: &Path, data: &[u8]) -> Result<(), ComputerError> {
        check(path, true)?;
        self.0.write_file(path, data).await
    }

    async fn write_file_identity(
        &self,
        path: &Path,
        data: &[u8],
    ) -> Result<Option<FileIdentity>, ComputerError> {
        check(path, true)?;
        self.0.write_file_identity(path, data).await
    }

    async fn delete_file(&self, path: &Path) -> Result<(), ComputerError> {
        check(path, true)?;
        self.0.delete_file(path).await
    }

    async fn file_exists(&self, path: &Path) -> Result<bool, ComputerError> {
        self.0.file_exists(path).await
    }
}
