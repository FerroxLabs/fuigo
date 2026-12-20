//! F2-SHARE: the agent host owns the MCP sharing pool (design section 1).
//!
//! The host creates one [`HostShare`] on the agent's runtime before the first session, hands its pool to the agent,
//! and closes it alongside the session flush on every exit. Dropping it (unwind, early error) kills every shared
//! child at once. An embedder that never creates one keeps every server private.

use fuigo_mcp::share_pool::ShareHost;
pub use fuigo_mcp::share_pool::SharePool;

pub struct HostShare(ShareHost);

impl HostShare {
    /// Call on the runtime that drives the agent: shared children are started and reaped there.
    pub fn new() -> Self {
        Self(ShareHost::new(tokio::runtime::Handle::current()))
    }

    pub fn pool(&self) -> SharePool {
        self.0.pool()
    }

    /// Stop admission, end every generation and wait a bounded time for their exits. A server that is still running
    /// when the grace ends is killed; that is reported for diagnostics only, never as a failed exit.
    pub async fn close(self) {
        if let Err(error) = self.0.close().await {
            tracing::info!(%error, "MCP sharing closed after forced cleanup");
        }
    }
}

impl Default for HostShare {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_closed_host_admits_nothing() {
        let host = HostShare::new();
        let pool = host.pool();
        host.close().await;
        assert!(pool.is_closed());
    }
}
