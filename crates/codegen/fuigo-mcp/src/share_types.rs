use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::process::Command;

use crate::servers::DeferredStartCheck;

/// Resolved child inputs. Keep these out of logs and persisted state.
pub struct KeyInput<'a> {
    pub named_definition_digest: &'a str,
    pub argv: &'a [OsString],
    pub env: &'a [(OsString, OsString)],
    pub cwd: &'a Path,
    pub sandbox: &'a ShareSandbox,
    pub account: &'a ShareAccount,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ShareSandbox {
    pub profile: String,
    pub read_roots: Vec<PathBuf>,
    pub write_roots: Vec<PathBuf>,
    pub network_limits: Vec<String>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ShareAccount {
    pub id: String,
    pub endpoint: String,
    pub tenant: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct ShareKey(pub(crate) [u8; 32]);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SourceRevision(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionIncarnation(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct MembershipId(pub(crate) u64);

/// Move-only. Preparation and spawn must agree on the exact command and environment.
#[non_exhaustive]
pub struct Prepared {
    pub(crate) command: Command,
    pub(crate) valid: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) denylist: u64,
    pub(crate) key: ShareKey,
    pub(crate) revision: SourceRevision,
    pub(crate) start_check: DeferredStartCheck,
    pub(crate) source: ShareKey,
    pub(crate) name: String,
    pub(crate) startup: Duration,
    pub(crate) client: crate::servers::McpClientTimeoutOverrides,
    pub(crate) env_check: Box<dyn Fn(&Command) -> bool + Send + Sync>,
    pub(crate) sent_credential: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShareStatus {
    Starting,
    Ready,
    Draining,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareChange {
    pub status: ShareStatus,
    pub generation: u64,
    pub tools_revision: u64,
    pub resources_revision: u64,
}

pub struct ShareView {
    pub change: ShareChange,
    pub(crate) name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ShareError {
    #[error("Lookup must wait for the shared server")]
    Waiting,
    #[error("Shared server unavailable until reconnect or config change")]
    Unavailable,
    #[error("Sharing has closed")]
    Closed,
    #[error("Launch changed")]
    Stale,
    #[error("Sharing timed out")]
    Timeout,
    #[error("Shared server failed to start")]
    Start,
    #[error("Shared server exit was not confirmed")]
    Reap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PrivateReason {
    #[error("Unknown account")]
    Account,
    #[error("Launch folder differs")]
    Folder,
    #[error("Unresolved program")]
    Program,
    #[error("Session ID in launch")]
    SessionId,
    #[error("Unstable environment")]
    Environment,
    #[error("Wire diagnostics enabled")]
    WireDiagnostics,
    #[error("Launch changed")]
    LaunchChanged,
}

impl ShareKey {
    #[doc(hidden)]
    pub fn from_synthetic_digest(digest: [u8; 32]) -> Self {
        Self(digest)
    }
}
