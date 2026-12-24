//! The file write of a reject, supplied by the owner of the session's files.
//!
//! The tracker decides what a file should hold; the writer puts it there, or
//! leaves the file alone when it no longer holds what the tracker read.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

/// One file a reject changes.
#[derive(Debug, Clone)]
pub struct RejectWrite {
    pub path: PathBuf,
    /// The bytes the reject was computed from (`None` = no file).
    pub expected: Option<Vec<u8>>,
    /// The content to put there (`None` = delete the file).
    pub new: Option<String>,
    /// The user approved replacing the whole file, their own edits included.
    pub approved: bool,
}

type WriteFuture = Pin<Box<dyn Future<Output = std::io::Result<bool>> + Send>>;

/// Writes `new` only while the file still holds `expected`. `Ok(false)` = it
/// does not, and nothing was written.
#[derive(Clone)]
pub struct RejectWriter(Arc<dyn Fn(RejectWrite) -> WriteFuture + Send + Sync>);

impl RejectWriter {
    pub fn new<F, Fut>(write: F) -> Self
    where
        F: Fn(RejectWrite) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = std::io::Result<bool>> + Send + 'static,
    {
        Self(Arc::new(move |w| Box::pin(write(w))))
    }

    pub(crate) async fn write(&self, write: RejectWrite) -> std::io::Result<bool> {
        (self.0)(write).await
    }
}

impl std::fmt::Debug for RejectWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RejectWriter")
    }
}
