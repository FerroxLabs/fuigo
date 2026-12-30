use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tokio::sync::{mpsc, watch};

use fuigo_acp_lib::AcpAgentGatewaySender as GatewaySender;

use crate::session::SessionCommand;
use crate::session::persistence::PersistenceMsg;

/// Advertised in `initialize`'s `clientCapabilities._meta` by a client that draws MCP image thumbnails (a Fuigo
/// pager on a Kitty-protocol terminal). Absent or false: MCP image previews are not saved.
pub const INLINE_IMAGE_PREVIEWS_CAPABILITY: &str = "fuigo/inlineImagePreviews";
/// Per-session spelling a leader injects into session `_meta` (a leader multiplexes clients).
pub const CLIENT_INLINE_IMAGE_PREVIEWS_META: &str = "clientInlineImagePreviews";
/// Sent once by a client that learned only after `initialize` that it draws MCP image thumbnails (a Ghostty reached
/// over SSH, known by its XTVERSION reply). A leader consumes it and tells the agent the sessions the client views.
pub const INLINE_IMAGE_PREVIEWS_ON_METHOD: &str = "fuigo/inline_image_previews_on";

#[derive(Default)]
pub(crate) struct ScreenControl {
    pub detached: bool,
    pub active: Option<tokio_util::sync::CancellationToken>,
}

/// Session-scoped client gates shared by [`NotificationSender`] and [`crate::session::SessionHandle`].
#[derive(Clone)]
pub(crate) struct SessionClientCaps {
    pub status_line: Arc<AtomicBool>,
    pub host_owns_screen: Arc<AtomicBool>,
    pub screen: Arc<parking_lot::Mutex<ScreenControl>>,
    pub user_message_echo: Arc<AtomicBool>,
    pub pager_dream: Arc<AtomicBool>,
    /// The attached client draws MCP image thumbnails; shared with the tool layer as
    /// [`fuigo_tools::types::resources::InlineImagePreviews`].
    pub inline_image_previews: Arc<AtomicBool>,
    /// Where a folder-trust grant the session makes itself (`/trust`, the `/hooks` Trust action) is reported, so the
    /// agent settles it as it settles the modal's grant (design F5 §2 goal 1, §9.4 B2). `None`: nobody settles it.
    pub folder_trust_grants: Option<mpsc::UnboundedSender<SessionTrustChange>>,
    /// Child actors live outside the resident registry. Weak senders never keep one alive.
    mcp_children: Arc<parking_lot::Mutex<Vec<mpsc::WeakUnboundedSender<SessionCommand>>>>,
}

impl SessionClientCaps {
    pub(crate) fn new(status_line: bool, user_message_echo: bool) -> Self {
        Self {
            status_line: Arc::new(AtomicBool::new(status_line)),
            host_owns_screen: Arc::default(),
            screen: Arc::default(),
            user_message_echo: Arc::new(AtomicBool::new(user_message_echo)),
            pager_dream: Arc::default(),
            inline_image_previews: Arc::default(),
            folder_trust_grants: None,
            mcp_children: Default::default(),
        }
    }

    /// A subagent's caps. It shares the parent's MCP preview flag, so a subagent's screenshots are saved while
    /// the client on the parent session draws thumbnails, and stop when it no longer does.
    pub(crate) fn for_child(&self) -> Self {
        Self {
            mcp_children: self.mcp_children.clone(),
            folder_trust_grants: self.folder_trust_grants.clone(),
            inline_image_previews: self.inline_image_previews.clone(),
            ..Self::new(false, true)
        }
    }

    pub(crate) fn register_child(&self, tx: &mpsc::UnboundedSender<SessionCommand>) {
        let mut children = self.mcp_children.lock();
        children.retain(|tx| tx.strong_count() > 0);
        children.push(tx.downgrade());
    }

    pub(crate) fn update_child_mcp_servers(&self, configs: &[agent_client_protocol::McpServer]) {
        for child in self
            .mcp_children
            .lock()
            .iter()
            .filter_map(|tx| tx.upgrade())
        {
            let _ = child.send(SessionCommand::UpdateMcpServers {
                mcp_servers: configs.to_vec(),
                respond_to: tokio::sync::oneshot::channel().0,
            });
        }
    }

    /// Whether the attached client draws MCP image thumbnails.
    pub(crate) fn with_inline_image_previews(self, wanted: bool) -> Self {
        self.inline_image_previews
            .store(wanted, std::sync::atomic::Ordering::Relaxed);
        self
    }

    /// Report the session's own folder-trust changes to `grants`.
    pub(crate) fn with_folder_trust_grants(
        mut self,
        grants: mpsc::UnboundedSender<SessionTrustChange>,
    ) -> Self {
        self.folder_trust_grants = Some(grants);
        self
    }
}

pub(crate) enum SessionTrustChange {
    Granted(SessionGrant),
    Revoked {
        session_id: agent_client_protocol::SessionId,
        key: std::path::PathBuf,
    },
    /// The trust question granted a folder; its own reload reaches `reloaded`.
    GrantedByPrompt {
        reloaded: Vec<agent_client_protocol::SessionId>,
    },
}

/// A folder-trust grant a session made itself, for the agent's grant settlement (`MvpAgent::settle_session_grant`).
pub(crate) struct SessionGrant {
    pub session_id: agent_client_protocol::SessionId,
    pub cwd: std::path::PathBuf,
    pub outcome: fuigo_workspace::folder_trust::GrantOutcome,
}

pub(crate) struct NotificationSender {
    pub gateway: GatewaySender,
    /// When false, notifications are persisted but NOT forwarded to the client.
    /// Opened by `MvpAgent::load_session` when the client explicitly loads the session.
    pub gateway_enabled: Arc<AtomicBool>,
    pub persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    pub disk_full: watch::Receiver<bool>,
    pub client_caps: SessionClientCaps,
}

impl NotificationSender {
    pub(crate) fn is_disk_full(&self) -> bool {
        *self.disk_full.borrow()
    }

    pub(crate) fn live_user_message_echo(&self) -> bool {
        self.client_caps
            .user_message_echo
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

#[cfg(test)]
pub(crate) fn idle_disk_full_rx() -> watch::Receiver<bool> {
    watch::channel(false).1
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    /// R-449 review: a subagent follows the parent session's MCP preview flag, both ways.
    #[test]
    fn a_subagent_shares_the_parents_preview_flag() {
        let parent = super::SessionClientCaps::new(false, true).with_inline_image_previews(true);
        let child = parent.for_child();
        assert!(child.inline_image_previews.load(Ordering::Relaxed));
        parent.inline_image_previews.store(false, Ordering::Relaxed);
        assert!(!child.inline_image_previews.load(Ordering::Relaxed));
    }
}
