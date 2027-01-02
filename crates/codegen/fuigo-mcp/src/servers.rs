//! MCP server integration using the official rmcp SDK.

use fuigo_telemetry::region;
use fuigo_telemetry::region::Parent;
use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::sync::{Arc, LazyLock};

use agent_client_protocol as acp;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt, BufReader},
    process::{ChildStderr, Command},
    sync::{Mutex, Notify},
};

use rmcp::{
    ClientHandler, ClientLifecycleMode, ClientServiceExt,
    model::{
        CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation,
        PaginatedRequestParams,
    },
    service::{
        ClientInitializeError, NotificationContext, RequestContext, RoleClient, RunningService,
        ServiceError,
    },
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{
        StreamableHttpClientTransport, Transport,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};

use tokio_util::sync::CancellationToken;

pub use crate::auth_status::McpOauthDiscovery;
use crate::auth_status::{HttpAuthDecision, decide_http_auth_from_disk};
use crate::oauth::OAUTH_DISCOVERY_TIMEOUT;
use crate::oauth_config::McpOAuthConfig;

use fuigo_tools::types::{
    output::{MCPOutput, ToolOutput},
    tool::{ToolKind, ToolNamespace},
    tool_metadata::ToolMetadata,
};
use fuigo_tools::util::{ProcessGroup, ProcessScope};

/// MCP tool name delimiter: server names are qualified as `"server__tool"`.
/// Canonical definition lives in `fuigo_workspace_types`; re-exported here for callers that historically imported it from this module.
pub use fuigo_workspace_types::MCP_TOOL_NAME_DELIMITER;

pub use crate::tool_name::{
    MCP_QUALIFIED_NAME_MAX_CHARS, McpToolAdmissionError, PROVIDER_TOOL_NAME_MAX_CHARS,
    parse_mcp_qualified_name, parse_mcp_tool_name, qualify_mcp_tool_name, validate_tool_name,
};

/// Advisory local session routing, never authentication.
pub const GROK_AGENT_ID_HEADER: &str = "X-Grok-Agent-ID";

/// Reqwest 0.13 twin of the 0.12 adapters in `fuigo_extra_ca`.
fn with_extra_root_certificates(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    crate::http_policy::configure(builder)
}

/// Max protocol icons kept per server/tool at ingest.
pub const MAX_MCP_ICONS_PER_ENTITY: usize = 8;

/// Max bytes for a single icon `src` (including data URIs) at ingest.
pub const MAX_MCP_ICON_SRC_BYTES: usize = 64 * 1024;

/// Max bytes for a single icon `mime_type` string at ingest.
pub const MAX_MCP_ICON_MIME_TYPE_BYTES: usize = 128;

/// Max size tokens kept per icon (`48x48`, `any`, …) at ingest.
pub const MAX_MCP_ICON_SIZES: usize = 8;

/// Max bytes for a single size token at ingest.
pub const MAX_MCP_ICON_SIZE_TOKEN_BYTES: usize = 32;

/// Wire theme for MCP protocol icons.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum McpIconTheme {
    Light,
    Dark,
    #[serde(other)]
    Unknown,
}

/// ACP-facing MCP protocol icon (SEP-973), mirrored from rmcp so clients never depend on the quarantined SDK types.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct McpIcon {
    pub src: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<McpIconTheme>,
}

impl McpIcon {
    /// Convert an rmcp icon with ingest rules: trim `src`, allow only `https://` and `data:image/…`, drop empty/oversized values.
    pub fn from_rmcp(icon: rmcp::model::Icon) -> Option<Self> {
        let src = icon.src.trim();
        if src.is_empty() || src.len() > MAX_MCP_ICON_SRC_BYTES {
            return None;
        }
        if !is_allowed_mcp_icon_src(src) {
            return None;
        }
        let theme = match icon.theme {
            Some(rmcp::model::IconTheme::Light) => Some(McpIconTheme::Light),
            Some(rmcp::model::IconTheme::Dark) => Some(McpIconTheme::Dark),
            _ => None,
        };
        let mime_type = icon.mime_type.and_then(|mime| {
            let mime = mime.trim();
            if mime.is_empty() || mime.len() > MAX_MCP_ICON_MIME_TYPE_BYTES {
                None
            } else {
                Some(mime.to_owned())
            }
        });
        let sizes = icon.sizes.map(|sizes| {
            sizes
                .into_iter()
                .filter_map(|size| {
                    let size = size.trim();
                    if size.is_empty() || size.len() > MAX_MCP_ICON_SIZE_TOKEN_BYTES {
                        None
                    } else {
                        Some(size.to_owned())
                    }
                })
                .take(MAX_MCP_ICON_SIZES)
                .collect::<Vec<_>>()
        });
        let sizes = sizes.filter(|sizes| !sizes.is_empty());
        Some(Self {
            src: src.to_owned(),
            mime_type,
            sizes,
            theme,
        })
    }

    pub fn from_rmcp_list(icons: Option<Vec<rmcp::model::Icon>>) -> Vec<Self> {
        icons
            .unwrap_or_default()
            .into_iter()
            .filter_map(Self::from_rmcp)
            .take(MAX_MCP_ICONS_PER_ENTITY)
            .collect()
    }
}

fn is_allowed_mcp_icon_src(src: &str) -> bool {
    src.starts_with("data:image/") || src.starts_with("https://")
}

/// Sanitize an MCP server or tool name into a single safe path segment (e.g. `"user-Hugging Face"` becomes `user-Hugging_Face`).
/// Shared so the per-server folder advertised in the prompt matches the tool files on disk.
pub fn sanitize_descriptor_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// Result of a diff-based MCP config update.
#[derive(Debug)]
pub struct McpConfigDiff {
    /// Server names that are new or had their config changed.
    pub added: Vec<McpServerName>,
    /// Server names that were removed or had their config changed (old instance torn down).
    pub removed: Vec<McpServerName>,
    /// Server names whose config is identical, so their clients stay alive.
    pub retained: Vec<McpServerName>,
    pub retained_cached: Vec<McpServerName>,
    pub removed_in_backoff: Vec<McpServerName>,
}

/// MCP server name used as the key in client/tool maps (e.g. `"github"`, `"fuigo_com_linear"`).
pub type McpServerName = String;

pub const MCP_CALL_NOT_SENT: &str = "MCP call was not sent";
pub const MCP_CALL_RESULT_UNKNOWN: &str = "MCP call was sent, its result is unknown";

/// Unqualified MCP tool name (e.g. `"create_issue"`, without the `server__` prefix).
type ToolName = String;

/// Typed state machine for MCP-pool initialization.
///
/// Lifecycle:
///
/// ```text
///   ┌─────────────┐  try_start  ┌──────────────────────┐
///   │  NotStarted │ ──────────▶ │  Starting{handshakes}│
///   └─────────────┘ ◀── cancel ─┴──────────┬───────────┘
///         ▲                                │ finish
///         │ cancel                         ▼
///         │                  ┌──────────────────────────┐
///         └──────────────────┤  Finished{handshakes}    │
///                            └──────────────────────────┘
/// ```
///
/// `Starting` is the pre-`finish_init` window; `Finished` is the post-`finish_init` window where background handshakes may still be draining.
#[derive(Debug, Default)]
pub enum InitProgress {
    /// Init has never been started, or was cancelled / reset by a config change.
    #[default]
    NotStarted,
    /// `try_start_init` was called; per-server tasks may be spawning; `finish_init` has NOT yet fired.
    /// `handshaking` tracks the set of servers whose background handshake is in flight.
    Starting {
        handshaking: std::collections::HashSet<McpServerName>,
    },
    /// `finish_init` fired (deliberately early, so the session is not blocked on MCP for non-MCP work).
    /// Background per-server handshakes may still be running; `handshaking` shrinks as each completes.
    /// `is_complete()` returns `true` only when it is empty.
    Finished {
        handshaking: std::collections::HashSet<McpServerName>,
    },
}

impl InitProgress {
    /// True iff every per-server handshake has settled and `finish_init` has fired.
    /// Pairs with [`Self::is_in_progress`].
    pub fn is_complete(&self) -> bool {
        matches!(self, Self::Finished { handshaking } if handshaking.is_empty())
    }

    /// True iff any init work is outstanding: either we are pre-`finish_init`, or per-server handshakes are still in flight in the background.
    pub fn is_in_progress(&self) -> bool {
        match self {
            Self::Starting { .. } => true,
            Self::Finished { handshaking } => !handshaking.is_empty(),
            Self::NotStarted => false,
        }
    }

    /// True iff `finish_init` has fired, regardless of whether background handshakes are still draining.
    /// Used for diagnostic logging that tells the pre-finish window apart from finished with handshakes still draining.
    pub fn has_finished_init(&self) -> bool {
        matches!(self, Self::Finished { .. })
    }

    /// True iff the named server is currently handshaking.
    pub fn is_server_handshaking(&self, name: &str) -> bool {
        match self {
            Self::Starting { handshaking } | Self::Finished { handshaking } => {
                handshaking.contains(name)
            }
            Self::NotStarted => false,
        }
    }

    /// Iterate over server names whose background handshake is still in flight.
    /// Empty when [`Self::NotStarted`] or fully complete.
    pub fn handshaking_servers(&self) -> impl Iterator<Item = &McpServerName> {
        match self {
            Self::Starting { handshaking } | Self::Finished { handshaking } => {
                Some(handshaking.iter())
            }
            Self::NotStarted => None,
        }
        .into_iter()
        .flatten()
    }

    /// Number of in-flight per-server handshakes.
    pub fn handshaking_count(&self) -> usize {
        match self {
            Self::Starting { handshaking } | Self::Finished { handshaking } => handshaking.len(),
            Self::NotStarted => 0,
        }
    }

    /// Transition `NotStarted` to `Starting` with an empty handshaking set.
    /// Returns `true` on successful transition, `false` if init was already started or finished.
    pub fn try_start(&mut self) -> bool {
        if matches!(self, Self::NotStarted) {
            *self = Self::Starting {
                handshaking: std::collections::HashSet::new(),
            };
            true
        } else {
            false
        }
    }

    /// Transition `Starting` to `Finished`, preserving the handshaking set.
    /// No-op if already `Finished`; warns and stays put if called from `NotStarted`, which would be a caller bug.
    pub fn finish(&mut self) {
        match self {
            Self::Starting { handshaking } => {
                // Move only the inner set, leaving the outer `&mut self` ready to be reassigned
                // `mem::take(self)` would force a `NotStarted` placeholder and a redundant put-back in the already-Finished arm below
                let handshaking = std::mem::take(handshaking);
                *self = Self::Finished { handshaking };
            }
            // Idempotent: already past the finish boundary
            // Per-server handshakes continue draining via `mark_handshake_complete`
            Self::Finished { .. } => {}
            Self::NotStarted => {
                tracing::warn!(
                    "InitProgress::finish called from NotStarted; staying in NotStarted"
                );
            }
        }
    }

    /// Transition any state to `NotStarted`, clearing all per-server progress.
    /// Used on generation mismatch (config change racing active init) and on full reset.
    pub fn cancel(&mut self) {
        *self = Self::NotStarted;
    }

    /// Add names to the handshaking set; only meaningful in `Starting` or `Finished`.
    /// Warns if called from `NotStarted`: a handshake starting without `try_start_init` is a caller bug.
    pub fn mark_handshaking(&mut self, names: impl IntoIterator<Item = McpServerName>) {
        match self {
            Self::Starting { handshaking } | Self::Finished { handshaking } => {
                handshaking.extend(names);
            }
            Self::NotStarted => {
                tracing::warn!("InitProgress::mark_handshaking called from NotStarted; ignoring");
            }
        }
    }

    /// Remove a server from the handshaking set (on success or failure of its handshake).
    /// No-op if not present or if `NotStarted`.
    pub fn mark_handshake_complete(&mut self, name: &str) {
        match self {
            Self::Starting { handshaking } | Self::Finished { handshaking } => {
                handshaking.remove(name);
            }
            Self::NotStarted => {}
        }
    }

    /// Clear the handshaking set entirely.
    /// The proxy-mode and bg-handshake completion paths use it as a defensive sweep after the per-server `mark_handshake_complete` calls.
    /// It leaves the set empty before/after `finish_init` fires.
    pub fn clear_handshaking(&mut self) {
        match self {
            Self::Starting { handshaking } | Self::Finished { handshaking } => {
                handshaking.clear();
            }
            Self::NotStarted => {}
        }
    }
}

/// One in-process SDK MCP server registration: its tool-namespace name and the SDK-side id echoed back in `fuigo/mcp/sdk_call`.
/// A named struct (rather than a `(String, String)` tuple) so callers can't transpose the two strings.
/// `Deserialize`d from a `_meta["fuigo/mcp/servers"]` entry, so the `serverId` wire field name is declared (and serde-checked) exactly once here.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct AcpServerEntry {
    pub name: McpServerName,
    #[serde(rename = "serverId")]
    pub server_id: String,
}

/// The session's in-process SDK MCP servers (declared via `_meta["fuigo/mcp/servers"]`), bundled with the shared reverse-RPC invoker.
/// Held as `McpState::acp_mcp: Option<_>` so the servers and the invoker are present or absent together.
/// The registry survives `update_configs` clears; config reloads only touch `configs`/`owned_clients`.
/// Per-server config.toml overrides are NOT cached here; they are re-resolved per init (see [`McpState::build_pending_acp_clients`]).
struct AcpMcpRegistry {
    /// Registered servers (`name -> serverId`).
    servers: Vec<AcpServerEntry>,
    /// Shared reverse-RPC invoker all these servers' tools are called through (emits `fuigo/mcp/sdk_call` over the ACP connection).
    invoker: Arc<dyn crate::acp_transport::AcpReverseInvoker>,
}

/// Consolidated MCP state behind a single lock. Generation counter detects stale inits.
/// Retry lifecycle of a server whose spawn failed as unreachable ([`McpError::Unreachable`]).
/// `Cooling` waits out the backoff; `InFlight` marks a running respawn attempt and carries the token that attempt must present to settle.
/// An in-flight server is never handed to another trigger, and a token invalidated by config teardown makes the stale attempt's results unusable.
///
/// `started_at` bounds an attempt's exclusivity: an attempt whose future was cancelled (turn cancel, session shutdown mid-await) never settles.
/// After [`McpState::UNREACHABLE_ATTEMPT_LEASE`] such a server becomes takeable again with a fresh token.
/// The zombie attempt's old token then no-ops on settle and its client (if any) is discarded on the failed `finish`.
#[derive(Debug, Clone, Copy)]
enum UnreachableRetry {
    Cooling {
        retry_at: std::time::Instant,
    },
    InFlight {
        token: u64,
        started_at: std::time::Instant,
    },
}

/// Admitted server list shared with the session handle.
///
/// `update_configs` and `update_configs_diff` publish into this cell, so a handle that cloned it at spawn sees the
/// current seat, including headers. A fork snapshots that list instead of the spawn-time overlay.
#[derive(Clone)]
pub struct AdmittedMcpServers(Arc<parking_lot::Mutex<Vec<acp::McpServer>>>);

impl AdmittedMcpServers {
    pub fn new(servers: Vec<acp::McpServer>) -> Self {
        Self(Arc::new(parking_lot::Mutex::new(servers)))
    }

    /// Copy the list. Forks keep this copy; later seat switches do not rewrite it.
    pub fn snapshot(&self) -> Vec<acp::McpServer> {
        self.0.lock().clone()
    }

    pub fn replace(&self, servers: Vec<acp::McpServer>) {
        *self.0.lock() = servers;
    }
}

impl Default for AdmittedMcpServers {
    fn default() -> Self {
        Self::new(Vec::new())
    }
}

struct ServerRecord {
    id: u64,
    lifetime: CancellationToken,
    scope: Option<ProcessScope>,
    population: Option<CancellationToken>,
    population_returned: bool,
    restarts: usize,
    restart: std::sync::Weak<()>,
    restart_backoff: std::sync::Weak<()>,
    share_retry_at: Option<tokio::time::Instant>,
    list_sequence: u64,
    accepted_list: u64,
    relist_pending: bool,
    starting_client: Option<u64>,
    replaced: bool,
}

impl Default for ServerRecord {
    fn default() -> Self {
        static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            id: NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            lifetime: CancellationToken::new(),
            scope: None,
            population: None,
            population_returned: false,
            restarts: 0,
            restart: std::sync::Weak::new(),
            restart_backoff: std::sync::Weak::new(),
            share_retry_at: None,
            list_sequence: 0,
            accepted_list: 0,
            relist_pending: false,
            starting_client: None,
            replaced: false,
        }
    }
}

impl Drop for ServerRecord {
    fn drop(&mut self) {
        self.lifetime.cancel();
        if let Some(done) = &self.population {
            done.cancel();
        }
        if let Some(scope) = &self.scope {
            retire_scope(scope);
        }
    }
}

pub struct McpState {
    pub configs: Vec<acp::McpServer>,
    /// Shared with the session handle. Private so commits go through [`Self::update_configs`] /
    /// [`Self::update_configs_diff`].
    admitted: AdmittedMcpServers,
    pub meta_config_map: McpMetaConfigMap,
    servers: HashMap<McpServerName, ServerRecord>,
    /// Clients owned by this session; cleared on config changes.
    pub owned_clients: crate::owned_clients::OwnedClients,
    /// Clients inherited from parent via `SharedMcpPool`; never cleared by config changes.
    pub shared_clients: HashMap<McpServerName, Arc<McpClient>>,
    share_leases: HashMap<McpServerName, crate::share_pool::Lease>,
    /// F2-SHARE: per lease, this session's live check (revoked, disabled or untrusted refuses), run off the session
    /// thread before every pooled call and listing.
    share_gates: HashMap<McpServerName, DeferredStartCheck>,
    /// F2-SHARE design 2: a subagent's links to its parent's pooled memberships, with the parent's live check.
    inherited_leases:
        HashMap<McpServerName, (crate::share_pool::InheritedLease, DeferredStartCheck)>,
    /// F2-SHARE: per opted-in server, the fixed text `/mcps` shows ("Shared …" or "Private — reason"). Stays empty
    /// while no server opts in, so the status of an unshared session is unchanged.
    share_notes: HashMap<McpServerName, String>,
    /// F2-SHARE: this session's own call settings per published lease.
    share_settings: HashMap<McpServerName, PooledCallSettings>,
    /// F2-SHARE (REVIEW-2 item 1): a subagent's calls on an inherited lease use its parent's settings, as an inherited
    /// private client keeps the parent's.
    inherited_settings: HashMap<McpServerName, PooledCallSettings>,
    /// F2-SHARE (REVIEW-2 item 4): inherited leases whose first listing has not run yet; a subagent's first request
    /// waits for them.
    inherited_unlisted: std::collections::HashSet<McpServerName>,
    /// F2-SHARE: this session's liveness signal for the pool; dropping the state (session exit) revokes every
    /// membership it holds.
    share_endpoint: Option<(
        tokio::sync::mpsc::Sender<()>,
        tokio::sync::mpsc::Receiver<()>,
    )>,
    shared_parent: std::sync::Weak<Mutex<McpState>>,
    pending_replacements: Vec<McpServerName>,
    /// The session's in-process SDK MCP servers and their shared invoker/overrides; `None` when the session has none. See [`AcpMcpRegistry`].
    /// Kept out of `configs` (the closed `acp::McpServer` enum) so it survives `update_configs` clears.
    acp_mcp: Option<AcpMcpRegistry>,
    /// Init lifecycle behind the [`InitProgress`] state machine, which rules out nonsensical combinations like "initialized AND initializing".
    /// Private on purpose: external callers must go through the typed transition methods, not poke the variant directly.
    init_progress: InitProgress,
    pub generation: u64,
    completed_population: Option<u64>,
    population_work: std::collections::HashSet<McpServerName>,
    pub pending_list_replies: usize,
    list_replies_closed: bool,
    snapshot_revision: u64,
    /// Maps qualified tool name to its `_meta` from MCP tools/list. Populated during init.
    pub mcp_tool_meta: HashMap<String, serde_json::Value>,
    /// Maps qualified tool name to its protocol `icons` from MCP tools/list.
    pub mcp_tool_icons: HashMap<String, Vec<McpIcon>>,
    /// HTTP servers that support OAuth but haven't been authenticated yet.
    pub auth_required: std::collections::HashSet<McpServerName>,
    /// Servers whose background init failed (handshake error, `tools/list` error, or overall init timeout) even though a client object exists.
    /// Each maps to a short failure cause surfaced to the model in the MCP reminder.
    /// Surfaced as `Unavailable` in status snapshots, so a server that never finished init (e.g. wedged on `tools/list`) does not show as `Ready`.
    /// Cleared when the server begins a fresh init attempt.
    pub init_failed: std::collections::HashMap<McpServerName, String>,
    /// F2 A1: servers whose tools were registered from the tool cache before their handshake finished.
    /// Their tools are usable (a call parks in `ensure_initialized`), so the Blocking wait and the "still connecting"
    /// reminder leave them out. Removed when the live list reconciles or the handshake fails.
    /// A server that starts on first use (F2 A2) is here too, until its first start: its `Ready` event, not init,
    /// settles it ([`Self::settle_deferred_start`]).
    pub cached: std::collections::HashSet<McpServerName>,
    /// Per server, the raw `tools/list` behind THIS session's last registrations (live or cached), so a
    /// `tools/list_changed` re-list can tell whether this session's tools changed. Per session, not per client: a
    /// subagent listing an inherited client records into its own state.
    pub listed_tools: HashMap<McpServerName, Vec<rmcp::model::Tool>>,
    /// Where init sends a queued re-list once it is reconciled (the session's re-list task).
    pub relist_tx: Option<tokio::sync::mpsc::UnboundedSender<McpRelist>>,
    /// Servers whose last spawn failed because the endpoint was unreachable (connectivity, not auth; see [`McpError::Unreachable`]).
    /// Its keys are a subset of [`Self::init_failed`]'s; cleared together with it.
    /// Drives `retry_unreachable_servers` so a transient network blip in a handshake does not permanently strip the session of the server's tools.
    unreachable_retry: std::collections::HashMap<McpServerName, UnreachableRetry>,
    /// Monotonic source for [`UnreachableRetry::InFlight`] attempt tokens.
    unreachable_attempt_counter: u64,
    /// Per-server set of unqualified tool names that the user has disabled.
    /// Persisted to `~/.fuigo/config.toml` under `[mcp_servers.<name>].disabled_tools`.
    pub disabled_tools: HashMap<McpServerName, std::collections::HashSet<ToolName>>,
    /// Stashed registrations for disabled tools so they can be re-enabled without a full MCP re-init (no need to call `list_tools` again).
    pub disabled_tool_registrations: HashMap<String, McpToolRegistration>,
    event_writer: fuigo_session_events::EventWriter,
    /// Sender wired by the session actor to its `StatusDispatcher` task.
    /// When `Some`, the state and every [`McpClient`] reached through [`Self::all_clients`] / [`Self::get_client`] forward [`McpClientEvent`]s here.
    /// Events are coalesced and fanned out as ACP `fuigo/mcp/server_status` notifications.
    ///
    /// Intentionally `None` in subagent-pool / shared-pool snapshots ([`SharedMcpPool`]), where the **parent** session owns the notification flow.
    /// Clients in those snapshots inherit the parent's `Arc<McpClient>`, with the parent's `notify_tx` still pointing at the parent.
    /// Duplicating event flow into a subagent would double-push every event.
    ///
    /// **Private on purpose.** Callers MUST go through [`Self::set_client_event_tx`], which fans the sender into every `owned_clients` entry.
    /// A direct field write would leave already-owned clients with `notify_tx = None`.
    /// That silently drops their `tools/list_changed`, `Ready`, and `HandshakeFailed` emits.
    /// Read access is via [`Self::client_event_tx`].
    client_event_tx: Option<tokio::sync::mpsc::UnboundedSender<McpClientEvent>>,
    elicitation_job_tx: Option<crate::elicitation::ElicitationInbox>,
    /// Where throttled MCP `notifications/progress` for this session's tool calls go (see [`crate::progress`]).
    /// `None` for sessions that forward no progress (tests, headless runs).
    progress_sink: Option<crate::progress::McpProgressSink>,
}

impl McpState {
    pub fn new(configs: Vec<acp::McpServer>) -> Self {
        Self::new_with_meta(configs, McpMetaConfigMap::new())
    }

    pub fn new_with_meta(configs: Vec<acp::McpServer>, meta_config_map: McpMetaConfigMap) -> Self {
        let admitted = AdmittedMcpServers::new(configs.clone());
        let mut state = Self {
            configs,
            admitted,
            meta_config_map,
            servers: HashMap::new(),
            owned_clients: crate::owned_clients::OwnedClients::new(),
            shared_clients: HashMap::new(),
            share_leases: HashMap::new(),
            share_gates: HashMap::new(),
            inherited_leases: HashMap::new(),
            share_notes: HashMap::new(),
            share_settings: HashMap::new(),
            inherited_settings: HashMap::new(),
            inherited_unlisted: Default::default(),
            share_endpoint: None,
            shared_parent: Default::default(),
            pending_replacements: Vec::new(),
            acp_mcp: None,
            init_progress: InitProgress::default(),
            generation: 0,
            completed_population: None,
            population_work: Default::default(),
            pending_list_replies: 1,
            list_replies_closed: false,
            snapshot_revision: 0,
            mcp_tool_meta: HashMap::new(),
            mcp_tool_icons: HashMap::new(),
            auth_required: std::collections::HashSet::new(),
            init_failed: HashMap::new(),
            cached: std::collections::HashSet::new(),
            listed_tools: HashMap::new(),
            relist_tx: None,
            unreachable_retry: HashMap::new(),
            unreachable_attempt_counter: 0,
            disabled_tools: HashMap::new(),
            disabled_tool_registrations: HashMap::new(),
            event_writer: fuigo_session_events::EventWriter::noop(),
            client_event_tx: None,
            elicitation_job_tx: None,
            progress_sink: None,
        };
        state.sync_server_records();
        state
    }

    /// Install (or remove) the [`McpClientEvent`] sender owned by the session-actor `StatusDispatcher`.
    ///
    /// Synchronous: the per-client slot is a `parking_lot::Mutex`, so the iteration does not hold `&mut McpState` across `.await`.
    ///
    /// Side effect: clones the sender into every existing client's shared `notify_tx` slot.
    /// New clients added later (e.g. a config diff re-spawning a server) MUST be wired by the caller via [`McpClient::set_event_tx`].
    /// Do that before `get_tool_registrations` so `ensure_initialized`'s `Ready`/`HandshakeFailed` emit fires with `Some(tx)`.
    /// The `FuigoClientHandler` cloned during `try_handshake` then reads through the same Arc.
    pub fn set_client_event_tx(
        &mut self,
        tx: Option<tokio::sync::mpsc::UnboundedSender<McpClientEvent>>,
    ) {
        self.client_event_tx = tx.clone();
        for client in self.owned_clients.values() {
            client.set_event_tx(tx.clone());
        }
        // Shared clients are intentionally NOT wired here
        // See the `client_event_tx` doc-comment for why a subagent must not duplicate the parent's event flow
    }

    /// Returns the sender wired by [`Self::set_client_event_tx`], or `None` if no dispatcher is attached (subagent / shared-pool snapshot).
    /// Exposed as a getter rather than a `pub` field so the fan-out contract on `client_event_tx` cannot be bypassed by a direct assignment.
    pub fn client_event_tx(&self) -> Option<tokio::sync::mpsc::UnboundedSender<McpClientEvent>> {
        self.client_event_tx.clone()
    }

    pub fn set_elicitation_tx(&mut self, tx: Option<crate::elicitation::ElicitationInbox>) {
        for client in self.owned_clients.values() {
            client.set_elicitation_tx(tx.clone());
        }
        self.elicitation_job_tx = tx;
    }

    pub fn elicitation_tx(&self) -> Option<crate::elicitation::ElicitationInbox> {
        self.elicitation_job_tx.clone()
    }

    /// Install the receiver of throttled tool-call progress (ACP `tool_call_update` in the shell).
    pub fn set_progress_sink(&mut self, sink: Option<crate::progress::McpProgressSink>) {
        self.progress_sink = sink;
    }

    pub fn progress_sink(&self) -> Option<crate::progress::McpProgressSink> {
        self.progress_sink.clone()
    }

    pub fn set_event_writer(&mut self, writer: fuigo_session_events::EventWriter) {
        self.event_writer = writer;
    }

    pub fn event_writer(&self) -> &fuigo_session_events::EventWriter {
        &self.event_writer
    }

    /// Snapshot tool icons for `mcp/list`.
    /// Empty clears any prior entry so a tools/list refresh without icons does not keep a stale set.
    pub fn record_tool_icons(&mut self, qualified_name: String, icons: Vec<McpIcon>) {
        if icons.is_empty() {
            self.mcp_tool_icons.remove(&qualified_name);
        } else {
            self.mcp_tool_icons.insert(qualified_name, icons);
        }
    }

    /// Register the session's in-process SDK MCP servers (`name -> serverId`) plus the reverse-RPC invoker.
    /// Held across `update_configs` clears so each init re-adds them.
    pub fn set_acp_servers(
        &mut self,
        servers: Vec<AcpServerEntry>,
        invoker: Arc<dyn crate::acp_transport::AcpReverseInvoker>,
    ) {
        self.acp_mcp = Some(AcpMcpRegistry { servers, invoker });
        self.sync_server_records();
    }

    /// Whether any in-process SDK MCP servers are registered (so the session knows to run MCP init even with no `configs`).
    pub fn has_acp_servers(&self) -> bool {
        self.acp_mcp
            .as_ref()
            .is_some_and(|acp| !acp.servers.is_empty())
    }

    /// Names of every registered in-process SDK server, connected or not (P189: the parked load's readiness).
    pub fn acp_server_names(&self) -> Vec<String> {
        self.acp_mcp
            .iter()
            .flat_map(|acp| acp.servers.iter().map(|entry| entry.name.to_string()))
            .collect()
    }

    /// Registered SDK servers not yet connected (no owned/shared client): the ones an init pass should build.
    /// Shared by [`build_pending_acp_clients`] and [`pending_acp_server_names`] so the "what to build" filter lives in one place.
    fn pending_acp_entries(&self) -> impl Iterator<Item = &AcpServerEntry> {
        self.acp_mcp.iter().flat_map(|acp| {
            acp.servers.iter().filter(|entry| {
                !self.owned_clients.contains_key(&entry.name)
                    && !self.shared_clients.contains_key(&entry.name)
            })
        })
    }

    /// Names of the SDK servers [`build_pending_acp_clients`] will build; used to mark them initializing before the (async) build.
    pub fn pending_acp_server_names(&self) -> Vec<String> {
        self.pending_acp_entries()
            .map(|entry| entry.name.to_string())
            .collect()
    }

    /// Build [`McpClient`]s for registered ACP servers not already connected.
    /// Appended to the init handshake batch so they register tools and land in `owned_clients` on the SAME path as HTTP/stdio servers.
    ///
    /// `overrides` is the per-server config.toml tuning (keyed by server name), resolved by the caller per init.
    /// Kept caller-side so this method stays pure (no file I/O under the `McpState` lock).
    pub fn build_pending_acp_clients(
        &self,
        overrides: &HashMap<String, McpClientTimeoutOverrides>,
    ) -> Vec<McpClient> {
        let Some(acp) = &self.acp_mcp else {
            return Vec::new();
        };
        self.pending_acp_entries()
            .map(|entry| {
                let mut client = McpClient::new_acp(
                    entry.name.clone(),
                    entry.server_id.clone(),
                    acp.invoker.clone(),
                    overrides.get(&entry.name),
                    self.meta_config_map.get(&entry.name),
                );
                if let Some(record) = self.servers.get(&entry.name) {
                    client.lifetime = record.lifetime.child_token();
                    client.server_id = Some(record.id);
                }
                client
            })
            .collect()
    }

    /// Check if a specific tool is disabled for a server (unqualified tool name).
    pub fn is_tool_disabled(&self, server_name: &str, tool_name: &str) -> bool {
        self.disabled_tools
            .get(server_name)
            .is_some_and(|set| set.contains(tool_name))
    }

    /// Handle clones share this cell. Forks call [`AdmittedMcpServers::snapshot`].
    pub fn admitted_servers(&self) -> AdmittedMcpServers {
        self.admitted.clone()
    }

    fn publish_admitted(&self) {
        self.admitted.replace(self.configs.clone());
    }

    /// Update configs and reset initialization state.
    /// Returns true if the configs actually changed, false if they were identical.
    pub fn update_configs(&mut self, new_configs: Vec<acp::McpServer>) -> bool {
        if mcp_servers_equal(&self.configs, &new_configs) {
            tracing::debug!("MCP configs unchanged, skipping update");
            return false;
        }

        self.servers.clear();
        self.clear_shared();
        // Clear owned clients only; shared (inherited) clients are untouched
        for client in self.owned_clients.values() {
            client.retire();
        }
        self.owned_clients.clear();
        self.mcp_tool_meta.clear();
        self.mcp_tool_icons.clear();
        self.disabled_tool_registrations.clear();
        self.configs = new_configs;
        self.sync_server_records();
        self.publish_admitted();
        self.init_progress.cancel();
        self.population_work.clear();
        self.auth_required.clear();
        self.init_failed.clear();
        self.cached.clear();
        self.listed_tools.clear();
        self.unreachable_retry.clear();
        self.generation = self.generation.wrapping_add(1);
        self.invalidate_tool_snapshot();
        true
    }

    pub fn server_id(&self, name: &str) -> Option<u64> {
        self.servers.get(name).map(|record| record.id)
    }

    pub fn configured_server_id(&mut self, name: &str) -> Option<u64> {
        let config = self
            .configs
            .iter()
            .find(|config| mcp_server_name(config) == name)?;
        let record = self.servers.entry(name.to_owned()).or_default();
        if matches!(config, acp::McpServer::Stdio(_)) {
            record.scope.get_or_insert_with(ProcessScope::default);
        }
        Some(record.id)
    }

    pub fn replaced_servers(&self) -> impl Iterator<Item = &str> {
        self.servers
            .iter()
            .filter(|(_, record)| record.replaced)
            .map(|(name, _)| name.as_str())
    }

    pub fn server_ids(&self) -> HashMap<McpServerName, u64> {
        self.servers
            .iter()
            .map(|(name, record)| (name.clone(), record.id))
            .collect()
    }

    pub fn server_lifetime(&self, name: &str, id: u64) -> Option<CancellationToken> {
        self.servers
            .get(name)
            .filter(|record| record.id == id)
            .map(|record| record.lifetime.clone())
    }

    pub fn note_starting_client(&mut self, client: &McpClient) {
        if let Some(record) = self.servers.get_mut(client.server_name())
            && client.server_id == Some(record.id)
        {
            record.starting_client = Some(client.client_id());
        }
    }

    pub fn accepts_client_event(&self, name: &str, source: McpEventSource) -> bool {
        let Some(record) = self
            .servers
            .get(name)
            .filter(|record| record.id == source.server_id)
        else {
            return false;
        };
        if self.share_leases.contains_key(name) {
            return false;
        }
        let current = self
            .owned_clients
            .get(name)
            .map(|client| client.client_id())
            .or(record.starting_client);
        current == source.client_id
    }

    pub fn relist_request(&self, name: &str) -> McpRelist {
        let source = self.servers.get(name).map(|record| McpEventSource {
            server_id: record.id,
            client_id: self
                .owned_clients
                .get(name)
                .map(|client| client.client_id())
                .or(record.starting_client),
        });
        McpRelist {
            server: name.to_owned(),
            source,
        }
    }

    pub fn claim_server_restart(&mut self, name: &str, id: u64) -> Option<Arc<()>> {
        if matches!(
            self.unreachable_retry.get(name),
            Some(UnreachableRetry::InFlight { .. })
        ) {
            return None;
        }
        let record = self
            .servers
            .get_mut(name)
            .filter(|record| record.id == id)?;
        if record.restart.upgrade().is_some() {
            return None;
        }
        let claim = Arc::new(());
        record.restart = Arc::downgrade(&claim);
        Some(claim)
    }

    pub fn begin_restart_backoff(&mut self, name: &str, id: u64) -> Option<Arc<()>> {
        let record = self
            .servers
            .get_mut(name)
            .filter(|record| record.id == id)?;
        let sleeping = Arc::new(());
        record.restart_backoff = Arc::downgrade(&sleeping);
        Some(sleeping)
    }

    pub fn pause_share_retry(&mut self, name: &str, id: u64) {
        if self.get_client(name).is_none()
            && self.shared_lease(name).is_none()
            && let Some(record) = self.servers.get_mut(name).filter(|record| record.id == id)
        {
            record.share_retry_at = Some(tokio::time::Instant::now() + DEFERRED_RETRY_COOLDOWN);
        }
    }

    pub fn claim_share_retry(&mut self, name: &str, renew: bool) -> Option<(u64, Arc<()>)> {
        if self.get_client(name).is_some() || self.shared_lease(name).is_some() {
            return None;
        }
        let record = self.servers.get(name)?;
        if record.share_retry_at? > tokio::time::Instant::now() && !renew {
            return None;
        }
        let id = record.id;
        Some((id, self.claim_server_restart(name, id)?))
    }

    pub fn restart_attempts(&self, name: &str, id: u64) -> Option<usize> {
        self.servers
            .get(name)
            .filter(|record| record.id == id)
            .map(|record| record.restarts)
    }

    pub fn record_restart_attempt(&mut self, name: &str, id: u64) -> bool {
        let Some(record) = self.servers.get_mut(name).filter(|record| record.id == id) else {
            return false;
        };
        record.restarts += 1;
        true
    }

    pub fn note_server_death(&mut self, name: &str, client: &McpClient) {
        if client.healthy_run_at_close()
            && let Some(record) = self.servers.get_mut(name)
        {
            record.restarts = 0;
        }
    }

    pub async fn client_for_call(
        state: &Mutex<Self>,
        name: &str,
        id: Option<u64>,
    ) -> Result<Option<Arc<McpClient>>, &'static str> {
        let pending = {
            let state = state.lock().await;
            if state.server_id(name) != id {
                return Err(MCP_CALL_NOT_SENT);
            }
            if let Some(client) = state.get_client(name) {
                return Ok(Some(client.clone()));
            }
            let Some(done) = state.pending_population(name) else {
                return Ok(None);
            };
            done
        };
        pending.cancelled().await;
        let state = state.lock().await;
        if state.server_id(name) != id {
            return Err(MCP_CALL_NOT_SENT);
        }
        Ok(state.get_client(name).cloned())
    }

    pub fn pending_population(&self, name: &str) -> Option<CancellationToken> {
        self.servers
            .get(name)?
            .population
            .as_ref()
            .filter(|done| !done.is_cancelled())
            .cloned()
    }

    pub fn populated_servers(&self) -> impl Iterator<Item = &str> {
        self.servers
            .iter()
            .filter(|(_, record)| record.population.is_some())
            .map(|(name, _)| name.as_str())
    }

    pub fn pending_populations(&self) -> HashMap<McpServerName, CancellationToken> {
        self.servers
            .iter()
            .filter_map(|(name, record)| {
                if record.population_returned {
                    return None;
                }
                let done = record
                    .population
                    .as_ref()
                    .filter(|done| !done.is_cancelled())?;
                Some((name.clone(), done.clone()))
            })
            .collect()
    }

    pub fn start_population_work(&mut self, name: &str, initial: bool) -> CancellationToken {
        let record = self.servers.get_mut(name).expect("configured MCP server");
        let done = CancellationToken::new();
        record.population = Some(done.clone());
        // Runtime recovery is independent of the initial progress round, even during a config merge.
        record.population_returned = !initial;
        done
    }

    pub fn set_population_work(
        &mut self,
        generation: u64,
        names: impl IntoIterator<Item = McpServerName>,
    ) {
        if self.generation == generation {
            self.population_work = names.into_iter().collect();
        }
    }

    pub fn tracks_population_progress(&self, name: &str) -> bool {
        self.population_work.contains(name)
    }

    pub fn population_progress(&self) -> Option<(u32, u32, Vec<&str>)> {
        if self.population_was_announced() {
            return None;
        }
        let mut pending = Vec::new();
        let mut connected = 0;
        for name in &self.population_work {
            if self
                .servers
                .get(name)
                .is_some_and(|record| record.population_returned)
            {
                connected += 1;
            } else if self.is_server_handshaking(name) && !self.cached.contains(name) {
                pending.push(name.as_str());
            }
        }
        pending.sort_unstable();
        Some((self.population_work.len() as u32, connected, pending))
    }

    pub fn queue_list_reply(&mut self) {
        if !self.list_replies_closed {
            self.pending_list_replies += 1;
        }
    }

    pub fn close_list_replies(&mut self) {
        self.list_replies_closed = true;
        self.pending_list_replies = 0;
        for record in self
            .servers
            .values()
            .filter(|record| record.population_returned)
        {
            if let Some(done) = &record.population {
                done.cancel();
            }
        }
    }

    pub fn population_was_announced(&self) -> bool {
        self.completed_population == Some(self.generation)
    }

    pub fn claim_population_completion(&mut self, generation: u64) -> bool {
        if self.generation != generation
            || !self.is_initialized()
            || self.completed_population == Some(generation)
        {
            return false;
        }
        self.completed_population = Some(generation);
        true
    }

    pub fn start_tool_list(&mut self, name: &str) -> u64 {
        let record = self.servers.entry(name.to_owned()).or_default();
        record.list_sequence += 1;
        record.list_sequence
    }

    pub fn settle_tool_list(
        &mut self,
        name: &str,
        sequence: u64,
        succeeded: bool,
        initial: bool,
    ) -> bool {
        if initial {
            self.settle_initial_tool_list(name);
        }
        let record = self.servers.entry(name.to_owned()).or_default();
        if sequence <= record.accepted_list {
            return false;
        }
        if succeeded {
            record.accepted_list = sequence;
        }
        true
    }

    pub fn accepted_tool_list(&self, name: &str) -> u64 {
        self.servers
            .get(name)
            .map_or(0, |record| record.accepted_list)
    }

    pub fn invalidate_tool_snapshot(&mut self) -> u64 {
        self.snapshot_revision += 1;
        self.snapshot_revision
    }

    pub fn tool_snapshot_revision(&self) -> u64 {
        self.snapshot_revision
    }

    pub fn queue_relist(&mut self, name: &str) {
        self.servers
            .entry(name.to_owned())
            .or_default()
            .relist_pending = true;
    }

    pub fn take_relist(&mut self, name: &str) -> bool {
        self.servers
            .get_mut(name)
            .is_some_and(|record| std::mem::take(&mut record.relist_pending))
    }

    /// Per-server teardown shared by config-update paths.
    /// Forgets every piece of per-server state so a removed or changed server leaves nothing stale behind.
    fn forget_server(&mut self, name: &str) {
        self.servers.remove(name);
        self.release_shared(name);
        if let Some(client) = self.owned_clients.remove(name) {
            client.retire();
        }
        self.auth_required.remove(name);
        self.init_failed.remove(name);
        self.cached.remove(name);
        self.listed_tools.remove(name);
        self.unreachable_retry.remove(name);
        self.init_progress.mark_handshake_complete(name);
        let prefix = format!("{}{}", name, MCP_TOOL_NAME_DELIMITER);
        self.mcp_tool_meta.retain(|k, _| !k.starts_with(&prefix));
        self.mcp_tool_icons.retain(|k, _| !k.starts_with(&prefix));
        self.disabled_tool_registrations
            .retain(|k, _| !k.starts_with(&prefix));
    }

    pub fn publish_shared(
        &mut self,
        id: u64,
        name: McpServerName,
        reservation: crate::share_pool::Reservation,
        view: &crate::share_types::ShareView,
        gate: DeferredStartCheck,
    ) -> Result<(), crate::share_types::ShareError> {
        if self.server_id(&name) != Some(id)
            || self.get_client(&name).is_some()
            || self.share_leases.contains_key(&name)
            || view.name != name
            || !self
                .configs
                .iter()
                .any(|config| mcp_server_name(config) == name)
        {
            return Err(crate::share_types::ShareError::Stale);
        }
        reservation.publish_with(view, |lease| {
            self.share_gates.insert(name.clone(), gate);
            self.share_leases.insert(name, lease);
        })
    }

    /// The endpoint a reservation watches: it closes when this state is dropped.
    pub fn share_endpoint(&mut self) -> tokio::sync::mpsc::Sender<()> {
        self.share_endpoint
            .get_or_insert_with(|| tokio::sync::mpsc::channel(1))
            .0
            .clone()
    }

    /// Names whose tools come from a pooled lease in this session.
    pub fn shared_lease_names(&self) -> impl Iterator<Item = &str> {
        self.share_leases.keys().map(String::as_str)
    }

    pub fn shared_lease(&self, name: &str) -> Option<&crate::share_pool::Lease> {
        self.share_leases.get(name)
    }

    pub fn release_shared(&mut self, name: &str) {
        drop(self.remove_shared(name));
    }

    pub fn detach_closed_shared(&mut self, name: &str) {
        if let Some(lease) = self.remove_shared(name) {
            lease.detach();
        }
    }

    fn remove_shared(&mut self, name: &str) -> Option<crate::share_pool::Lease> {
        self.share_gates.remove(name);
        self.share_notes.remove(name);
        self.share_settings.remove(name);
        self.share_leases.remove(name)
    }

    pub fn clear_shared(&mut self) {
        self.share_leases.clear();
        self.share_gates.clear();
        self.share_notes.clear();
        self.share_settings.clear();
    }

    /// Record this session's own call settings for its lease on `name`.
    pub fn set_share_settings(&mut self, name: &str, settings: PooledCallSettings) {
        self.share_settings.insert(name.to_owned(), settings);
    }

    /// This session's own call settings for a pooled server it holds, or its parent's for one it inherited; `None`
    /// for every other server.
    pub fn share_settings(&self, name: &str) -> Option<&PooledCallSettings> {
        match self.share_leases.contains_key(name) {
            true => self.share_settings.get(name),
            false => self
                .inherited_leases
                .contains_key(name)
                .then(|| self.inherited_settings.get(name))
                .flatten(),
        }
    }

    /// Record what `/mcps` says about an opted-in server's sharing.
    pub fn set_share_note(&mut self, name: &str, note: String) {
        self.share_notes.insert(name.to_owned(), note);
    }

    pub fn share_notes(&self) -> &HashMap<McpServerName, String> {
        &self.share_notes
    }

    /// The pooled clients this session reaches through its own leases or its parent's, for status. A name that also
    /// has an owned or inherited private client is left to [`Self::all_clients`].
    pub fn pooled_clients(&self) -> Vec<(McpServerName, Arc<McpClient>)> {
        let private = |name: &str| self.get_client(name).is_some();
        self.share_leases
            .iter()
            .filter_map(|(name, lease)| Some((name.clone(), lease.client()?)))
            .chain(
                self.inherited_leases
                    .iter()
                    .filter_map(|(name, (link, _))| Some((name.clone(), link.client()?))),
            )
            .filter(|(name, _)| !private(name))
            .collect()
    }

    pub fn pooled_membership(&self, name: &str) -> Option<crate::share_types::MembershipId> {
        self.share_leases
            .get(name)
            .map(crate::share_pool::Lease::id)
            .or_else(|| self.inherited_leases.get(name)?.0.id())
    }

    /// The live check of a published or inherited lease; see [`check_share_gate`].
    pub fn share_gate(&self, name: &str) -> Option<DeferredStartCheck> {
        match self.share_leases.contains_key(name) {
            true => self.share_gates.get(name).cloned(),
            false => self
                .inherited_leases
                .get(name)
                .map(|(_, gate)| gate.clone()),
        }
    }

    /// Names this subagent reaches through its parent's pooled memberships.
    pub fn inherited_lease_names(&self) -> Vec<McpServerName> {
        self.inherited_leases.keys().cloned().collect()
    }

    /// An inherited lease's first listing has not run yet (whatever its outcome).
    pub fn inherited_listing_pending(&self) -> bool {
        !self.inherited_unlisted.is_empty()
    }

    /// The first listing of the inherited lease `name` ran.
    pub fn inherited_listing_done(&mut self, name: &str) {
        self.inherited_unlisted.remove(name);
    }

    /// Count one call on this session's lease for `name`, or on the parent's lease a subagent inherited. `None`: no
    /// pooled server of that name. The deadline is `timeout_secs` of the generation's client from now.
    #[allow(clippy::type_complexity)]
    pub fn start_pooled_call(
        &self,
        name: &str,
        timeout_secs: impl FnOnce(&McpClient) -> u64,
    ) -> Option<
        Result<
            (
                Arc<McpClient>,
                crate::share_pool::ShareCall,
                tokio::time::Instant,
            ),
            crate::share_types::ShareError,
        >,
    > {
        use crate::share_types::ShareError;
        let deadline = |c: &McpClient| {
            tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs(c))
        };
        if let Some(lease) = self.share_leases.get(name) {
            let Some(client) = lease.client() else {
                return Some(Err(ShareError::Closed));
            };
            let deadline = deadline(&client);
            return Some(
                lease
                    .start_call(deadline)
                    .map(|call| (client, call, deadline)),
            );
        }
        let (inherited, _) = self.inherited_leases.get(name)?;
        let Some(client) = inherited.client() else {
            return Some(Err(ShareError::Closed));
        };
        let deadline = deadline(&client);
        Some(
            inherited
                .start_call(deadline)
                .map(|call| (client, call, deadline)),
        )
    }

    /// A subagent follows its parent's replacement under the inherited name: the parent's current membership for it,
    /// if the parent still holds one. Never a launch or key check of its own.
    pub async fn reinherit(&mut self, name: &str) -> bool {
        if !self.inherited_leases.contains_key(name) {
            return false;
        }
        let Some(parent) = self.shared_parent.upgrade() else {
            return false;
        };
        let parent = parent.lock().await;
        let settings = parent.share_settings(name).cloned();
        let fresh = match parent.share_leases.get(name) {
            Some(lease) => parent
                .share_gates
                .get(name)
                .map(|gate| (lease.inherit(), gate.clone())),
            None => parent.inherited_leases.get(name).cloned(),
        };
        drop(parent);
        match fresh {
            Some(link) => {
                self.inherited_leases.insert(name.to_owned(), link);
                match settings {
                    Some(settings) => self.inherited_settings.insert(name.to_owned(), settings),
                    None => self.inherited_settings.remove(name),
                };
                true
            }
            None => false,
        }
    }

    /// The child must also unregister these names from its own bridge.
    pub fn take_retired_shared_servers(&mut self) -> Vec<String> {
        let mut removed = Vec::new();
        self.shared_clients.retain(|name, client| {
            if !client.is_retired() {
                return true;
            }
            if !self.owned_clients.contains_key(name) {
                removed.push(name.clone());
            }
            false
        });
        for name in &removed {
            if !self
                .configs
                .iter()
                .any(|config| mcp_server_name(config) == name)
            {
                self.forget_server(name);
            }
        }
        self.pending_replacements.extend(removed.iter().cloned());
        removed
    }

    /// A parent can publish a replacement after the child has already dropped the old tools.
    pub async fn reimport_shared_clients(&mut self) -> Vec<(McpServerName, Arc<McpClient>)> {
        let mut replacements = Vec::new();
        if self.pending_replacements.is_empty() {
            return replacements;
        }
        let Some(parent) = self.shared_parent.upgrade() else {
            self.pending_replacements.clear();
            return replacements;
        };
        let parent = parent.lock().await;
        self.pending_replacements.retain(|name| {
            if self.configs.iter().any(|c| mcp_server_name(c) == name) {
                return false;
            }
            if let Some(client) = parent.get_client(name).filter(|c| !c.is_retired()) {
                self.shared_clients.insert(name.clone(), client.clone());
                replacements.push((name.clone(), client.clone()));
                return false;
            }
            parent.configs.iter().any(|c| mcp_server_name(c) == name)
        });
        replacements
    }

    /// Diff-based config update: only tears down servers whose config changed or were removed, keeps healthy unchanged servers alive.
    ///
    /// Returns `None` if configs are identical (no work needed), or `Some(diff)` describing which servers to add/remove.
    pub fn update_configs_diff(
        &mut self,
        new_configs: Vec<acp::McpServer>,
    ) -> Option<McpConfigDiff> {
        if mcp_servers_equal(&self.configs, &new_configs) {
            tracing::debug!("MCP configs unchanged, skipping update");
            return None;
        }

        let old_by_name: HashMap<&str, String> = self
            .configs
            .iter()
            .filter_map(|c| match serde_json::to_string(c) {
                Ok(json) => Some((mcp_server_name(c), json)),
                Err(e) => {
                    tracing::warn!(server = mcp_server_name(c), error = %e, "Failed to serialize MCP server config for diff");
                    None
                }
            })
            .collect();

        let new_by_name: HashMap<&str, String> = new_configs
            .iter()
            .filter_map(|c| match serde_json::to_string(c) {
                Ok(json) => Some((mcp_server_name(c), json)),
                Err(e) => {
                    tracing::warn!(server = mcp_server_name(c), error = %e, "Failed to serialize MCP server config for diff");
                    None
                }
            })
            .collect();

        let mut removed = Vec::new();
        let mut added = Vec::new();
        let mut retained = Vec::new();

        for (name, old_json) in &old_by_name {
            match new_by_name.get(name) {
                None => removed.push(name.to_string()),
                Some(new_json) if new_json != old_json => {
                    removed.push(name.to_string());
                }
                Some(_) => retained.push(name.to_string()),
            }
        }

        for (name, new_json) in &new_by_name {
            match old_by_name.get(name) {
                None => added.push(name.to_string()),
                Some(old_json) if old_json != new_json => {
                    added.push(name.to_string());
                }
                Some(_) => {}
            }
        }

        let retained_cached = retained
            .iter()
            .filter(|name| {
                self.cached.contains(*name)
                    && !self
                        .owned_clients
                        .get(name)
                        .is_some_and(|client| client.starts_on_first_use())
            })
            .cloned()
            .collect();
        let removed_in_backoff = removed
            .iter()
            .filter(|name| {
                !new_by_name.contains_key(name.as_str())
                    && self
                        .servers
                        .get(*name)
                        .is_some_and(|record| record.restart_backoff.upgrade().is_some())
            })
            .cloned()
            .collect();
        for name in &removed {
            self.forget_server(name);
        }
        for name in &added {
            self.servers.remove(name);
            self.listed_tools.remove(name);
        }

        tracing::info!(
            retained = retained.len(),
            added = added.len(),
            removed = removed.len(),
            "MCP config diff: {} retained, {} added, {} removed",
            retained.len(),
            added.len(),
            removed.len(),
        );

        self.configs = new_configs;
        self.sync_server_records();
        for name in &added {
            if removed.contains(name)
                && let Some(record) = self.servers.get_mut(name)
            {
                record.replaced = true;
            }
        }
        self.publish_admitted();
        self.init_progress.cancel();
        self.population_work.clear();
        self.generation = self.generation.wrapping_add(1);
        self.invalidate_tool_snapshot();

        Some(McpConfigDiff {
            added,
            removed,
            retained,
            retained_cached,
            removed_in_backoff,
        })
    }

    fn sync_server_records(&mut self) {
        for config in &self.configs {
            let record = self
                .servers
                .entry(mcp_server_name(config).to_owned())
                .or_default();
            if matches!(config, acp::McpServer::Stdio(_)) {
                record.scope.get_or_insert_with(ProcessScope::default);
            }
        }
        for name in self.acp_server_names() {
            self.servers.entry(name).or_default();
        }
    }

    /// Returns `true` only when init reached [`InitProgress::Finished`] AND every per-server handshake has settled (success or failure).
    ///
    /// The strict per-server check matters because session actors call [`Self::finish_init`] **early**, right after spawning processes.
    /// That way the session is not blocked on MCP for non-MCP work.
    /// Callers that gate MCP-tool dispatch on "is MCP actually ready" therefore need the *combined* check.
    /// Examples: the Blocking-strategy waits in `prepare_tool_definitions_timed`, `wait_for_mcp_initialized`, and the tool-dispatch fast path.
    /// Otherwise they would race the per-server handshakes and the first tool call would land inside the [`ClientState::Initializing`] window.
    ///
    /// Delegates to [`InitProgress::is_complete`]; see that doc for the full state machine.
    pub fn is_initialized(&self) -> bool {
        self.init_progress.is_complete()
    }

    /// Returns `true` whenever any init work is still outstanding: pre-`finish_init` OR a per-server handshake still running in the background.
    ///
    /// Pairs with [`Self::is_initialized`] across the window between the early [`Self::finish_init`] and the handshaking set draining.
    /// In that window `is_initialized()` is still `false` (per-server work remains) AND `is_initializing()` is `true`.
    /// So wait-loops keep waiting instead of kicking off a second init.
    pub fn is_initializing(&self) -> bool {
        self.init_progress.is_in_progress()
    }

    /// Returns `true` once `finish_init` has fired, regardless of whether per-server background handshakes are still draining.
    /// Used for diagnostic logging that tells the pre-finish window apart from post-finish with background work still draining.
    pub fn has_finished_init(&self) -> bool {
        self.init_progress.has_finished_init()
    }

    /// Borrow the underlying [`InitProgress`] state machine, primarily for tests that want to assert against the discriminant directly.
    pub fn init_progress(&self) -> &InitProgress {
        &self.init_progress
    }

    /// Try to start initialization.
    /// Returns `true` if we transitioned from [`InitProgress::NotStarted`] to [`InitProgress::Starting`].
    /// Returns `false` if init is already in progress or finished.
    pub fn try_start_init(&mut self) -> bool {
        if !self.init_progress.try_start() {
            return false;
        }
        self.sync_server_records();
        let pending = self.pending_populations();
        self.init_progress.mark_handshaking(pending.into_keys());
        true
    }

    /// Transition [`InitProgress::Starting`] to [`InitProgress::Finished`], preserving the per-server handshaking set.
    /// Called early (before per-server handshakes complete) so the session is unblocked for non-MCP work.
    /// `is_initialized()` still returns `false` until every handshake has reported via [`Self::mark_server_ready`].
    pub fn finish_init(&mut self) {
        self.init_progress.finish();
    }

    /// Cancel initialization back to [`InitProgress::NotStarted`].
    /// Used when generation changed during init (config change races with active init) and on full reset.
    pub fn cancel_init(&mut self) {
        self.init_progress.cancel();
        self.population_work.clear();
    }

    /// Add server names to the handshaking set; call after filtering `configs_to_start`, before spawning per-server tasks.
    /// Only meaningful in [`InitProgress::Starting`] / [`InitProgress::Finished`]; logs a warning otherwise.
    pub fn mark_servers_initializing(&mut self, names: impl IntoIterator<Item = McpServerName>) {
        let names: Vec<McpServerName> = names.into_iter().collect();
        // A fresh init attempt clears any prior failure for these servers so a server that recovers on retry stops showing as `Unavailable`
        // Goes through clear_init_failed so the unreachable-respawn schedule is dropped with it
        // A fresh attempt supersedes the schedule; a failure re-records it
        for name in &names {
            self.clear_init_failed(name);
        }
        self.init_progress.mark_handshaking(names);
    }

    /// Remove a server from the handshaking set (on success or failure of its handshake). Safe if not present.
    pub fn mark_server_ready(&mut self, name: &str) {
        self.init_progress.mark_handshake_complete(name);
        if let Some(record) = self.servers.get(name)
            && let Some(done) = &record.population
        {
            done.cancel();
        }
    }

    pub fn settle_initial_tool_list(&mut self, name: &str) -> bool {
        let Some(record) = self.servers.get_mut(name) else {
            return false;
        };
        if record.population_returned
            || record
                .population
                .as_ref()
                .is_none_or(CancellationToken::is_cancelled)
        {
            return false;
        }
        record.population_returned = true;
        self.mark_server_ready(name);
        self.cached.remove(name);
        if self.take_relist(name)
            && let Some(tx) = &self.relist_tx
        {
            let _ = tx.send(self.relist_request(name));
        }
        true
    }

    /// Record a per-server background-init failure for status reporting, routing it to the correct set so the two stay disjoint.
    ///
    /// `needs_auth` failures are owned by the auth state machine.
    /// Its recovery paths (`handle_mcp_auth_trigger`, `retry_auth_required_servers`) re-handshake and clear `auth_required`.
    /// Such servers must NOT also land in `init_failed`, or a server that authenticates would stay reported as `Unavailable` with zero tools.
    /// Every other failure (handshake / `tools/list` error or init timeout) goes to `init_failed` so the server surfaces as `Unavailable`.
    ///
    /// `detail` is a short cause stored for non-auth failures (the value in [`Self::init_failed`]); ignored for `needs_auth`.
    pub fn record_init_failure(&mut self, name: &str, needs_auth: bool, detail: Option<String>) {
        if needs_auth {
            self.clear_init_failed(name);
            self.auth_required.insert(name.to_string());
        } else {
            self.auth_required.remove(name);
            self.unreachable_retry.remove(name);
            self.init_failed
                .insert(name.to_string(), detail.unwrap_or_default());
        }
    }

    /// Clear a prior init failure for `name` (symmetric with [`Self::record_init_failure`]).
    /// Used by the reactive managed re-auth path so a server that recovers is no longer reported as `Unavailable` with a stale non-auth `detail`.
    pub fn clear_init_failed(&mut self, name: &str) {
        self.init_failed.remove(name);
        self.unreachable_retry.remove(name);
    }

    /// Minimum wait between spawn attempts for an unreachable server.
    /// Retry triggers (tool batches, `fuigo/mcp/list` refreshes) cannot dogpile the OAuth-discovery and probe timeout budget while a server is down.
    pub const UNREACHABLE_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

    /// Upper bound on an attempt's exclusivity (see [`UnreachableRetry`]).
    /// Far above any bounded spawn and handshake, so it only fires for attempts whose future was cancelled and can never settle.
    pub const UNREACHABLE_ATTEMPT_LEASE: std::time::Duration = std::time::Duration::from_secs(600);

    /// Record a spawn failure caused by an unreachable endpoint ([`McpError::Unreachable`]).
    /// Surfaces as `Unavailable` via [`Self::init_failed`] like any other init failure.
    /// Additionally schedules the server for a respawn attempt after [`Self::UNREACHABLE_RETRY_COOLDOWN`].
    /// Never demotes an in-flight attempt: its settle call owns the next transition.
    pub fn record_unreachable_failure(&mut self, name: &str, detail: String) {
        self.record_unreachable_failure_at(
            name,
            detail,
            std::time::Instant::now() + Self::UNREACHABLE_RETRY_COOLDOWN,
        );
    }

    /// Explicit-instant twin of [`Self::record_unreachable_failure`] so tests can place a candidate inside or beyond the cooldown window.
    #[doc(hidden)]
    pub fn record_unreachable_failure_at(
        &mut self,
        name: &str,
        detail: String,
        retry_at: std::time::Instant,
    ) {
        self.configured_server_id(name);
        self.auth_required.remove(name);
        self.init_failed.insert(name.to_string(), detail);
        if let Some(UnreachableRetry::InFlight { .. }) = self.unreachable_retry.get(name) {
            return;
        }
        self.unreachable_retry
            .insert(name.to_string(), UnreachableRetry::Cooling { retry_at });
    }

    /// Servers due for an unreachable-respawn attempt: cooling finished and the server is still configured.
    /// Each returned server transitions to `InFlight` with a fresh attempt token.
    /// An in-flight server is not a candidate, so concurrent triggers cannot double-spawn even while an attempt outlives the cooldown.
    /// The token is the attempt's proof of ownership: every settle path requires it.
    /// Config teardown (`forget_server` / full replace) invalidates it.
    /// A stale attempt can then neither install over a newer client nor re-pollute cleaned records.
    /// The next cooldown starts when the attempt settles as failed.
    pub fn renew_unreachable_spawns(&mut self) {
        let now = std::time::Instant::now();
        for (name, retry) in &mut self.unreachable_retry {
            if !self.owned_clients.contains_key(name)
                && !self.share_leases.contains_key(name)
                && let UnreachableRetry::Cooling { retry_at } = retry
            {
                *retry_at = now;
            }
        }
    }

    pub fn take_unreachable_retry_candidates(&mut self) -> Vec<(McpServerName, u64)> {
        self.take_unreachable_retry_candidates_at(std::time::Instant::now())
    }

    /// Explicit-instant twin of [`Self::take_unreachable_retry_candidates`] so tests can exercise the attempt lease without waiting it out.
    fn take_unreachable_retry_candidates_at(
        &mut self,
        now: std::time::Instant,
    ) -> Vec<(McpServerName, u64)> {
        let configured: std::collections::HashSet<&str> =
            self.configs.iter().map(mcp_server_name).collect();
        let due: Vec<McpServerName> = self
            .unreachable_retry
            .iter()
            .filter(|(name, state)| {
                configured.contains(name.as_str())
                    && self
                        .servers
                        .get(*name)
                        .is_none_or(|record| record.restart.upgrade().is_none())
                    && match state {
                        UnreachableRetry::Cooling { retry_at } => *retry_at <= now,
                        // A cancelled attempt never settles; reclaim it once its lease expires (the old token no-ops from here)
                        UnreachableRetry::InFlight { started_at, .. } => {
                            now.saturating_duration_since(*started_at)
                                > Self::UNREACHABLE_ATTEMPT_LEASE
                        }
                    }
            })
            .map(|(name, _)| name.clone())
            .collect();
        due.into_iter()
            .map(|name| {
                self.unreachable_attempt_counter += 1;
                let token = self.unreachable_attempt_counter;
                self.unreachable_retry.insert(
                    name.clone(),
                    UnreachableRetry::InFlight {
                        token,
                        started_at: now,
                    },
                );
                (name, token)
            })
            .collect()
    }

    /// True when `name` currently holds an in-flight attempt with `token`.
    fn owns_unreachable_attempt(&self, name: &str, token: u64) -> bool {
        matches!(
            self.unreachable_retry.get(name),
            Some(UnreachableRetry::InFlight { token: t, .. }) if *t == token
        )
    }

    /// Settle an attempt as recovered. Returns whether the attempt still owns the server (token match).
    /// A `false` means a config update tore the server down mid-attempt and the caller must discard its client.
    pub fn finish_unreachable_attempt(&mut self, name: &str, token: u64) -> bool {
        if !self.owns_unreachable_attempt(name, token) {
            return false;
        }
        self.unreachable_retry.remove(name);
        self.init_failed.remove(name);
        true
    }

    /// Settle an attempt as still-unreachable: restarts the cooldown (from now, i.e. when the attempt finished) and refreshes the failure detail.
    /// No-op for a stale token.
    pub fn settle_unreachable_attempt_failed(&mut self, name: &str, token: u64, detail: String) {
        if !self.owns_unreachable_attempt(name, token) {
            return;
        }
        self.init_failed.insert(name.to_string(), detail);
        self.unreachable_retry.insert(
            name.to_string(),
            UnreachableRetry::Cooling {
                retry_at: std::time::Instant::now() + Self::UNREACHABLE_RETRY_COOLDOWN,
            },
        );
    }

    /// Settle an attempt without keeping it retryable (terminal non-connectivity failure, or handoff to the auth-required flow).
    /// Returns whether the attempt still owned the server so the caller knows its follow-up records are legitimate.
    /// The `init_failed` entry is left to the caller.
    pub fn settle_unreachable_attempt_unretryable(&mut self, name: &str, token: u64) -> bool {
        if !self.owns_unreachable_attempt(name, token) {
            return false;
        }
        self.unreachable_retry.remove(name);
        true
    }

    /// Clear the entire handshaking set in one shot.
    /// Used as a defensive sweep after the per-server [`Self::mark_server_ready`] calls; cheap no-op if already empty.
    /// Callers: the proxy-mode "init complete" path and the bg-handshake completion path.
    pub fn mark_all_servers_ready(&mut self) {
        self.init_progress.clear_handshaking();
    }

    /// True iff the named server's handshake is still in flight.
    /// Used by status snapshots and tool-dispatch gating that need to know per-server progress without cloning the whole set.
    pub fn is_server_handshaking(&self, name: &str) -> bool {
        self.init_progress.is_server_handshaking(name)
    }

    /// Iterate over server names whose background handshake is still in flight.
    /// Empty when init has not started or has fully completed.
    pub fn handshaking_servers_iter(&self) -> impl Iterator<Item = &McpServerName> {
        self.init_progress.handshaking_servers()
    }

    /// Snapshot of the handshaking set as a cloned `HashSet`.
    /// Used by the status snapshot API where the caller wants an owned copy that survives lock release.
    pub fn handshaking_servers_cloned(&self) -> std::collections::HashSet<McpServerName> {
        self.init_progress.handshaking_servers().cloned().collect()
    }

    /// F2 A1 (L-265): every server still handshaking already has its tools from the cache (true when none is).
    pub fn all_handshaking_cached(&self) -> bool {
        // F2 A2: a re-init starts with the idle deferred servers already in `cached`, so before it has named its own
        // servers an empty set must not read as "nothing left to wait for".
        self.handshaking_servers_count() > 0
            && self
                .handshaking_servers_iter()
                .all(|name| self.cached.contains(name))
    }

    /// F2 A2: `server` reported `Ready`. When that was the first start of a deferred server, it stops being `cached`
    /// and `true` is returned: the caller re-lists it, which reconciles its cached tools with the live list. `false`
    /// for an eager cached server (init reconciles it) and for a predecessor's late event. A subagent asks this about
    /// the clients it inherited.
    pub async fn settle_deferred_start(&mut self, server: &str) -> bool {
        let Some(client) = self.get_client(server) else {
            return false;
        };
        if !client.starts_on_first_use()
            || !self.cached.contains(server)
            || client.state_kind().await != ClientStateKind::Ready
        {
            return false;
        }
        self.cached.remove(server);
        self.take_relist(server);
        true
    }

    /// Number of in-flight per-server handshakes.
    pub fn handshaking_servers_count(&self) -> usize {
        self.init_progress.handshaking_count()
    }

    /// Get current generation (for stale check after async init)
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Look up a client by server name.
    /// Owned clients take priority (they can override inherited ones).
    pub fn get_client(&self, name: &str) -> Option<&Arc<McpClient>> {
        self.owned_clients
            .get(name)
            .or_else(|| self.shared_clients.get(name))
    }

    /// Iterate over all clients (owned first, then shared, skipping shared entries whose name is overridden by an owned client).
    pub fn all_clients(&self) -> impl Iterator<Item = (&McpServerName, &Arc<McpClient>)> {
        self.owned_clients.iter().chain(
            self.shared_clients
                .iter()
                .filter(|(name, _)| !self.owned_clients.contains_key(name.as_str())),
        )
    }

    /// F2-SHARE: every client this session reaches, for reading what a client knows without sending
    /// (instructions, timeouts, names): [`Self::all_clients`] plus the pooled clients behind this session's leases and
    /// its parent's. Anything that SENDS to a pooled one goes through [`start_gated_pooled_call`].
    pub fn session_clients(&self) -> Vec<(McpServerName, Arc<McpClient>)> {
        self.all_clients()
            .map(|(name, client)| (name.clone(), Arc::clone(client)))
            .chain(self.pooled_clients())
            .collect()
    }

    /// Import shared clients from a parent pool snapshot.
    /// Clients whose name collides with an agent-definition-owned server are skipped (the owned server takes priority).
    pub fn import_shared_clients(&mut self, pool: &SharedMcpPool) {
        self.shared_parent = pool.parent.clone();
        let config_names: std::collections::HashSet<&str> =
            self.configs.iter().map(mcp_server_name).collect();
        for (name, client) in &pool.clients {
            if !config_names.contains(name.as_str()) {
                self.shared_clients.insert(name.clone(), Arc::clone(client));
            }
        }
        for (name, link) in &pool.leases {
            if !config_names.contains(name.as_str()) && !self.owned_clients.contains_key(name) {
                self.inherited_leases.insert(name.clone(), link.clone());
                self.inherited_unlisted.insert(name.clone());
                if let Some(settings) = pool.settings.get(name) {
                    self.inherited_settings
                        .insert(name.clone(), settings.clone());
                }
            }
        }
    }
}

/// Snapshot of an MCP connection pool, taken at subagent spawn time.
///
/// The HashMap is cloned (cheap, values are `Arc<McpClient>`), so the subagent's map is independent of the parent's.
/// The `Arc<McpClient>` entries are shared: both parent and child use the same transport.
/// Only a retired client's replacement can be imported later, under the same inherited name.
#[derive(Clone)]
pub struct SharedMcpPool {
    parent: std::sync::Weak<Mutex<McpState>>,
    clients: HashMap<McpServerName, Arc<McpClient>>,
    /// F2-SHARE: the parent's pooled memberships, as links that never keep them alive.
    leases: HashMap<McpServerName, (crate::share_pool::InheritedLease, DeferredStartCheck)>,
    /// The parent's own call settings for those memberships.
    settings: HashMap<McpServerName, PooledCallSettings>,
    configs: Vec<acp::McpServer>,
    meta_config_map: McpMetaConfigMap,
}

impl SharedMcpPool {
    pub async fn snapshot(parent: &Arc<Mutex<McpState>>) -> Option<Self> {
        let state = parent.lock().await;
        if state.owned_clients.is_empty()
            && state.shared_clients.is_empty()
            && state.share_leases.is_empty()
            && state.inherited_leases.is_empty()
        {
            return None;
        }
        let mut pool = Self::from_state(&state);
        pool.parent = Arc::downgrade(parent);
        Some(pool)
    }

    /// Create a snapshot from an existing `McpState`.
    /// Captures both owned and shared clients (deduped, owned wins).
    pub fn from_state(state: &McpState) -> Self {
        let clients: HashMap<McpServerName, Arc<McpClient>> = state
            .all_clients()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect();
        let leases = state
            .share_leases
            .iter()
            .filter_map(|(name, lease)| {
                let gate = state.share_gates.get(name)?;
                Some((name.clone(), (lease.inherit(), gate.clone())))
            })
            .chain(state.inherited_leases.clone())
            .filter(|(name, _)| !clients.contains_key(name))
            .collect::<HashMap<_, _>>();
        let settings = leases
            .keys()
            .filter_map(|name| Some((name.clone(), state.share_settings(name)?.clone())))
            .collect();
        Self {
            parent: Default::default(),
            clients,
            leases,
            settings,
            configs: state.configs.clone(),
            meta_config_map: state.meta_config_map.clone(),
        }
    }

    pub fn get_client(&self, name: &str) -> Option<&Arc<McpClient>> {
        self.clients.get(name)
    }

    pub fn len(&self) -> usize {
        self.clients.len() + self.leases.len()
    }

    pub fn is_empty(&self) -> bool {
        self.clients.is_empty() && self.leases.is_empty()
    }

    pub fn server_names(&self) -> impl Iterator<Item = &str> {
        self.clients
            .keys()
            .chain(self.leases.keys())
            .map(String::as_str)
    }

    pub fn configs(&self) -> &[acp::McpServer] {
        &self.configs
    }

    pub fn meta_config_map(&self) -> &McpMetaConfigMap {
        &self.meta_config_map
    }

    /// Retain only clients whose name satisfies `predicate`.
    ///
    /// Only filters the `clients` map; `configs` and `meta_config_map` are left unchanged.
    /// Callers that need config-level consistency should filter those separately.
    /// In the subagent inheritance path this is fine because `import_shared_clients` only iterates `clients`.
    pub fn retain_clients(&mut self, predicate: impl Fn(&str) -> bool) {
        self.clients.retain(|name, _| predicate(name));
        self.leases.retain(|name, _| predicate(name));
    }
}

/// Since `acp::McpServer` may not implement PartialEq, we serialize to JSON and compare.
/// This is only called during config updates, so the overhead is acceptable.
pub(crate) fn mcp_servers_equal(a: &[acp::McpServer], b: &[acp::McpServer]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    match (serde_json::to_string(a), serde_json::to_string(b)) {
        (Ok(a_json), Ok(b_json)) => a_json == b_json,
        _ => false, // If serialization fails, assume not equal
    }
}

/// Default timeout for an MCP server's `initialize` handshake and initial tool listing, used when no override is supplied.
/// 30s is generous enough that cold-start `uvx` / `uv run --with` stdio servers that download deps on first launch aren't killed mid-handshake.
/// The shell resolves env / config / requirements / remote overrides and injects them via `McpClientTimeoutOverrides`.
/// Page cap for one `tools/list` walk. A server that keeps returning cursors is cut off here.
const MAX_TOOL_LIST_PAGES: usize = 100;
/// Tool cap for one server; further tools are dropped with a warning.
const MAX_TOOLS_PER_SERVER: usize = 10_000;

/// Decides whether a `tools/list` walk must stop after a page that returned `next`. `pages` counts pages fetched so
/// far, `collected` the tools kept so far. Returns the reason to stop, or `None` to follow the cursor.
fn tool_list_stop_reason(
    pages: usize,
    collected: usize,
    next: &str,
    seen: &mut std::collections::HashSet<String>,
) -> Option<&'static str> {
    if pages >= MAX_TOOL_LIST_PAGES {
        Some("page cap reached")
    } else if collected >= MAX_TOOLS_PER_SERVER {
        Some("tool cap reached")
    } else if !seen.insert(next.to_string()) {
        Some("cursor repeated")
    } else {
        None
    }
}

const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 30;

/// Default timeout for individual tool calls.
const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 6000;

const HTTP_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a stdio server gets to exit after its transport closes before its process group is killed.
pub(crate) const STDIO_SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
/// Bound on writing a dropped call's `notifications/cancelled`, so a child that stopped reading stdin cannot keep the service alive.
const CANCEL_NOTIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

const ANONYMOUS_ACCESS_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Per-MCP-server config overrides from `_meta.mcpConfig` in session/new or session/load.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerMetaConfig {
    /// Init handshake timeout in ms. Overrides config.toml `startup_timeout_sec`.
    #[serde(default)]
    pub startup_timeout_ms: Option<u64>,
    /// Per-tool-call timeout in ms. Overrides config.toml `tool_timeout_sec`.
    #[serde(default)]
    pub tool_timeout_ms: Option<u64>,
    /// Per-tool timeout overrides in ms: `{ "create_issue": 120000, "search": 30000 }`.
    /// Overrides config.toml `tool_timeouts` (and `tool_timeout_sec`) for matching tools.
    #[serde(default)]
    pub tool_timeouts_ms: Option<HashMap<ToolName, u64>>,
    /// Also keep the raw base64 in tool-result text, in addition to the vision-token rendering.
    /// The agent can then decode and forward it via path-based tools like `send_file`.
    /// Costs ~2× tokens per image. Default `false`. See [`format_mcp_image`].
    #[serde(default)]
    pub expose_image_base64: Option<bool>,
}

/// Maps MCP server name to its per-server config overrides from `_meta.mcpConfig`.
pub type McpMetaConfigMap = HashMap<McpServerName, McpServerMetaConfig>;

/// Parse `mcpConfig` from a session request's `_meta`. Empty map if absent/invalid.
pub fn parse_mcp_meta_config(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> McpMetaConfigMap {
    meta.and_then(|m| m.get("mcpConfig"))
        .and_then(|v| serde_json::from_value::<McpMetaConfigMap>(v.clone()).ok())
        .unwrap_or_default()
}

/// MCP initialization strategy. Defined in `fuigo-telemetry`; re-exported here so existing call sites continue to work.
pub use fuigo_telemetry::enums::McpInitStrategy;

/// Closed set of reasons a server failed to start, decided from the error TYPE (never from message text), for clients
/// that must not show the raw error (a headless run). Sent on the wire as `failureKind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpFailureKind {
    /// The program could not be started (spawn failed).
    CommandNotStarted,
    /// The process started, then exited or closed its pipe before answering.
    ExitedBeforeAnswer,
    /// No answer within the start-up timeout.
    Timeout { secs: u64 },
    /// A network server that could not be reached.
    Unreachable,
    /// The server needs sign-in; reported by the auth flow, not as a start failure.
    /// Only ever set from typed evidence, see [`McpClient::start_failure_kind`].
    NeedsAuth,
    /// An HTTP/SSE server rejected the connection in a way that reads like an auth refusal (by its words only, no typed
    /// status). Reported as a start failure, because words alone are not proof that the server is waiting for sign-in.
    ServerRejected,
    /// Anything else.
    Other,
    /// A kind sent by a newer sender that this build does not know (never produced here; set by the lenient decoder).
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum McpError {
    #[error("MCP client error: {0}")]
    ClientError(String),

    #[error(transparent)]
    HeadersHelper(#[from] crate::headers_helper::HeadersHelperError),

    #[error("MCP server '{server}' timed out after {timeout_secs}s")]
    Timeout { server: String, timeout_secs: u64 },

    #[error("Failed to spawn MCP server '{server}': {source}")]
    SpawnFailed {
        server: String,
        source: std::io::Error,
    },

    #[error("MCP server '{server}' handshake failed: {source}")]
    HandshakeFailed {
        server: String,
        source: Box<ClientInitializeError>,
    },

    /// Pre-spawn gate: server needs OAuth but this session cannot complete interactive auth.
    #[error(
        "MCP server '{server}': Auth required (non-interactive session; authenticate in TUI or set Authorization header)"
    )]
    AuthRequired { server: String },

    /// Pre-spawn gate: neither OAuth discovery nor the anonymous-access probe could reach the server.
    /// A connectivity failure, not an auth verdict.
    /// Recorded as a retryable init failure so a transient network blip does not permanently strip the session of this server's tools.
    #[error("MCP server '{server}': unreachable during startup (connection failed; will retry)")]
    Unreachable { server: String },

    #[error("MCP service error: {0}")]
    ServiceError(#[from] ServiceError),
}

impl McpError {
    fn timeout(server: &str, duration: std::time::Duration) -> Self {
        Self::Timeout {
            server: server.to_string(),
            timeout_secs: duration.as_secs(),
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(
            self,
            Self::Timeout { .. } | Self::ServiceError(ServiceError::Timeout { .. })
        )
    }

    pub fn safe_detail(&self) -> String {
        match self {
            Self::Timeout { .. }
            | Self::AuthRequired { .. }
            | Self::Unreachable { .. }
            | Self::HeadersHelper(_) => self.to_string(),
            Self::SpawnFailed { server, source } => {
                let reason = match source.kind() {
                    std::io::ErrorKind::NotFound => "command not found",
                    std::io::ErrorKind::PermissionDenied => "permission denied",
                    _ if source.get_ref().is_some_and(|e| e.is::<StartRefused>()) => {
                        "start was refused"
                    }
                    _ => "could not start the command",
                };
                format!("Failed to spawn MCP server '{server}': {reason}")
            }
            Self::HandshakeFailed { server, .. } => {
                let reason = match self.failure_kind() {
                    McpFailureKind::ExitedBeforeAnswer => "the server exited before answering",
                    McpFailureKind::Unreachable => "the connection failed",
                    _ if self.has_typed_http_auth_status() => "authentication required",
                    _ => "the server did not complete initialization",
                };
                format!("MCP server '{server}' handshake failed: {reason}")
            }
            Self::ServiceError(error) => safe_service_error(error).to_owned(),
            Self::ClientError(_) => "MCP client request failed".to_owned(),
        }
    }

    /// The closed failure reason for this error, from the error TYPE only. The error text is never read, so a dead server
    /// whose message happens to say "unauthorized" is not mistaken for one that wants sign-in. Sign-in evidence that
    /// depends on the client (transport, OAuth) is added by [`McpClient::start_failure_kind`], which callers must use.
    pub fn failure_kind(&self) -> McpFailureKind {
        match self {
            Self::SpawnFailed { .. } => McpFailureKind::CommandNotStarted,
            Self::Timeout { timeout_secs, .. } => McpFailureKind::Timeout {
                secs: *timeout_secs,
            },
            Self::Unreachable { .. } => McpFailureKind::Unreachable,
            Self::HandshakeFailed { source, .. } => handshake_failure_kind(source),
            Self::AuthRequired { .. } => McpFailureKind::NeedsAuth,
            Self::ClientError(_) | Self::HeadersHelper(_) | Self::ServiceError(_) => {
                McpFailureKind::Other
            }
        }
    }

    /// Typed proof that an HTTP server refused for auth: the transport's own `AuthRequired` (401) or `InsufficientScope`
    /// (403) variants, or a reqwest error carrying a numeric 401/403 status. Words in the message are NOT evidence.
    fn has_typed_http_auth_status(&self) -> bool {
        match self {
            Self::AuthRequired { .. } => true,
            Self::HandshakeFailed { source, .. } => init_error_has_typed_auth_status(source),
            _ => false,
        }
    }

    pub fn error_category(&self) -> fuigo_session_events::McpErrorCategory {
        use fuigo_session_events::McpErrorCategory;
        match self {
            Self::SpawnFailed { .. } => McpErrorCategory::SpawnFailed,
            Self::Timeout { .. } => McpErrorCategory::Timeout,
            Self::HandshakeFailed { .. } => McpErrorCategory::HandshakeFailed,
            Self::AuthRequired { .. } => McpErrorCategory::AuthRequired,
            // Connectivity failure surfaced at spawn time.
            Self::Unreachable { .. } => McpErrorCategory::SpawnFailed,
            Self::ClientError(_) | Self::HeadersHelper(_) | Self::ServiceError(_) => {
                McpErrorCategory::ClientError
            }
        }
    }

    pub fn server_name(&self) -> Option<&str> {
        match self {
            Self::SpawnFailed { server, .. }
            | Self::Timeout { server, .. }
            | Self::HandshakeFailed { server, .. }
            | Self::AuthRequired { server }
            | Self::Unreachable { server } => Some(server),
            Self::ClientError(_) | Self::HeadersHelper(_) | Self::ServiceError(_) => None,
        }
    }

    /// True if this error indicates the server rejected us for auth reasons (a credential re-fetch could help).
    /// Timeout/spawn failures can't be cured by re-fetching credentials, so they're never auth.
    pub fn is_auth_rejection(&self) -> bool {
        match self {
            Self::AuthRequired { .. } => true,
            Self::HandshakeFailed { source, .. } => is_auth_rejection_message(&source.to_string()),
            Self::ServiceError(e) => is_auth_rejection_message(&e.to_string()),
            Self::ClientError(s) => is_auth_rejection_message(s),
            Self::Timeout { .. }
            | Self::SpawnFailed { .. }
            | Self::Unreachable { .. }
            | Self::HeadersHelper(_) => false,
        }
    }

    /// True if the server could not be reached at all during startup: a retryable connectivity failure (see [`Self::Unreachable`]).
    pub fn is_unreachable(&self) -> bool {
        matches!(self, Self::Unreachable { .. })
    }

    /// True for failures that say nothing about the server being broken (only about the path to it) and are therefore worth an automatic respawn.
    /// Matches the typed connectivity verdicts ([`Self::Unreachable`], [`Self::Timeout`]).
    /// Also matches handshake/client errors whose message is a transport-level failure (connection refused/reset mid-handshake).
    /// Protocol rejections and malformed responses stay non-retryable.
    pub fn is_transient_connectivity(&self) -> bool {
        match self {
            Self::Unreachable { .. } | Self::Timeout { .. } => true,
            Self::HandshakeFailed { source, .. } => is_transport_error_message(&source.to_string()),
            Self::ClientError(s) => is_transport_error_message(s),
            Self::ServiceError(e) => is_transport_error_message(&e.to_string()),
            Self::SpawnFailed { .. } | Self::AuthRequired { .. } | Self::HeadersHelper(_) => false,
        }
    }

    /// The never-connected subset of [`Self::is_transient_connectivity`].
    pub fn is_connect_failure(&self) -> bool {
        match self {
            Self::Unreachable { .. } => true,
            Self::HandshakeFailed { source, .. } => {
                init_error_is_connect_phase(source)
                    || is_connect_failure_message(&source.to_string())
            }
            Self::ClientError(s) => is_connect_failure_message(s),
            Self::ServiceError(e) => is_connect_failure_message(&e.to_string()),
            Self::Timeout { .. }
            | Self::SpawnFailed { .. }
            | Self::AuthRequired { .. }
            | Self::HeadersHelper(_) => false,
        }
    }
}

fn handshake_failure_kind(err: &ClientInitializeError) -> McpFailureKind {
    if init_error_is_connect_phase(err) {
        return McpFailureKind::Unreachable;
    }
    match err {
        ClientInitializeError::ConnectionClosed(_) => McpFailureKind::ExitedBeforeAnswer,
        // A transport error on the child-process transport is the pipe breaking under us
        ClientInitializeError::TransportError { error, .. }
            if error.transport_type_id == std::any::TypeId::of::<SafeTokioChildProcess>() =>
        {
            McpFailureKind::ExitedBeforeAnswer
        }
        _ => McpFailureKind::Other,
    }
}

fn init_error_has_typed_auth_status(err: &ClientInitializeError) -> bool {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    let ClientInitializeError::TransportError { error, .. } = err else {
        return false;
    };
    match error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
    {
        Some(StreamableHttpError::AuthRequired(_) | StreamableHttpError::InsufficientScope(_)) => {
            true
        }
        Some(StreamableHttpError::Client(e)) => e.status().is_some_and(|c| {
            c == reqwest::StatusCode::UNAUTHORIZED || c == reqwest::StatusCode::FORBIDDEN
        }),
        _ => false,
    }
}

/// F2-SHARE: one session's own settings for its calls to a pooled server, resolved as a private client of
/// it would resolve them (`_meta` over the session's config over the defaults). Two sessions may differ; each call
/// uses its own session's.
#[derive(Clone, Debug)]
pub struct PooledCallSettings {
    tool_timeout_sec: u64,
    tool_timeouts: HashMap<ToolName, u64>,
    expose_image_base64: bool,
}

impl PooledCallSettings {
    pub fn resolve(
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> Self {
        let (_, tool_timeout_sec, tool_timeouts) = McpClient::load_timeouts(overrides, meta_config);
        Self {
            tool_timeout_sec,
            tool_timeouts,
            expose_image_base64: McpClient::load_expose_image_base64(overrides, meta_config),
        }
    }

    pub fn tool_timeout_for(&self, tool: &str) -> u64 {
        self.tool_timeouts
            .get(tool)
            .copied()
            .unwrap_or(self.tool_timeout_sec)
    }

    /// The timeout for a call to `tool`, or for a request that names no tool (a resource).
    pub fn timeout_for(&self, tool: Option<&str>) -> u64 {
        tool.map_or(self.tool_timeout_sec, |tool| self.tool_timeout_for(tool))
    }
}

/// F2-SHARE: a counted call on this session's lease for `server`, or on its parent's, for a request outside
/// the model's tool path (a direct or hook call to `tool`, a resource when `None`). The session's gate runs first, off
/// the session thread and without its lock. The deadline follows this session's own settings (REVIEW-2 item 1), as a
/// model call's does. `None`: no pooled server of that name here.
#[allow(clippy::type_complexity)]
pub async fn start_gated_pooled_call(
    state: &tokio::sync::Mutex<McpState>,
    server: &str,
    tool: Option<&str>,
    definition: Option<u64>,
) -> Option<
    Result<
        (
            Arc<McpClient>,
            crate::share_pool::ShareCall,
            tokio::time::Instant,
        ),
        String,
    >,
> {
    let (gate, member) = {
        let state = state.lock().await;
        if state.server_id(server) != definition {
            return Some(Err(MCP_CALL_NOT_SENT.into()));
        }
        (state.share_gate(server)?, state.pooled_membership(server))
    };
    if let Err(reason) = check_share_gate(gate.clone(), server).await {
        return Some(Err(format!("{MCP_CALL_NOT_SENT}: {reason}")));
    }
    let gated = tokio::time::Instant::now();
    let mut state = state.lock().await;
    if state.server_id(server) != definition || state.pooled_membership(server) != member {
        return Some(Err(MCP_CALL_NOT_SENT.to_string()));
    }
    // REVIEW-2 item 1: this session's own settings (its parent's for an inherited lease), as for a model call.
    let timeout = |state: &McpState| {
        let own = state.share_settings(server).cloned();
        move |c: &McpClient| match (own, tool) {
            (Some(own), tool) => own.timeout_for(tool),
            (None, Some(tool)) => c.tool_timeout_for(tool),
            (None, None) => c.tool_timeout_sec(),
        }
    };
    // A subagent follows its parent's replacement under the inherited name, as a model call does.
    let started = match state.start_pooled_call(server, timeout(&state)) {
        Some(Err(_)) if state.reinherit(server).await => {
            state.start_pooled_call(server, timeout(&state))
        }
        started => started,
    };
    drop(state);
    // REVIEW-2 item 2: a call that waited for the session lock after its gate checks again before anything is sent, as
    // a model call does; dropping the counted call on a refusal sends nothing.
    if let Some(Ok(_)) = &started
        && gated.elapsed() > SHARE_GATE_FRESH
        && let Err(reason) = check_share_gate(gate, server).await
    {
        return Some(Err(format!("{MCP_CALL_NOT_SENT}: {reason}")));
    }
    started.map(|started| started.map_err(|e| format!("{MCP_CALL_NOT_SENT}: {e}")))
}

/// How long a passed gate counts for a pooled call; a call that waited longer before it was counted checks again.
const SHARE_GATE_FRESH: std::time::Duration = std::time::Duration::from_millis(50);

/// F2-SHARE: run a lease's live check on the blocking pool. `Err` names why this session may send nothing new.
pub async fn check_share_gate(gate: DeferredStartCheck, server: &str) -> Result<(), String> {
    let name = server.to_string();
    let verdict = tokio::task::spawn_blocking(move || gate(&name))
        .await
        .unwrap_or_else(|_| Some("the check failed".to_string()));
    match verdict {
        None => Ok(()),
        Some(reason) => Err(format!("MCP server '{server}' cannot be called: {reason}")),
    }
}

/// The failure kind of a local stdio start that never had a client of its own (F2-SHARE fallback).
pub fn stdio_start_failure_kind(error: &McpError) -> McpFailureKind {
    classify_start_failure(error, false, false)
}

/// The classification order for a failed start (shared by every push; see [`McpClient::start_failure_kind`]).
fn classify_start_failure(
    error: &McpError,
    is_http: bool,
    oauth_needs_auth: bool,
) -> McpFailureKind {
    // 1. Typed spawn-time sign-in gate.
    if matches!(error, McpError::AuthRequired { .. }) {
        return McpFailureKind::NeedsAuth;
    }
    // 2. Transport first: a stdio (or in-process) server never needs sign-in, whatever its text says.
    if !is_http {
        return error.failure_kind();
    }
    // 3. Typed evidence: an OAuth client, or a numeric/typed HTTP 401/403.
    if oauth_needs_auth || error.has_typed_http_auth_status() {
        return McpFailureKind::NeedsAuth;
    }
    // 4. Words alone: say so with a line instead of staying silent.
    if error.is_auth_rejection() {
        return McpFailureKind::ServerRejected;
    }
    error.failure_kind()
}

fn init_error_is_connect_phase(err: &ClientInitializeError) -> bool {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    let ClientInitializeError::TransportError { error, .. } = err else {
        return false;
    };
    matches!(
        error
            .error
            .downcast_ref::<StreamableHttpError<reqwest::Error>>(),
        Some(StreamableHttpError::Client(e)) if e.is_connect()
    )
}

/// Connect-level subset of [`is_transport_error_message`].
fn is_connect_failure_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "connection refused",
        "dns error",
        "network unreachable",
        "host unreachable",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Detect transport-level failures from the error message.
/// Used for error types that don't carry a typed connectivity verdict (handshake and client errors).
/// Same stable-`Display`-text approach as `is_auth_rejection_message`.
fn is_transport_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    [
        "connection refused",
        "connection reset",
        "connection closed",
        "broken pipe",
        "error sending request",
        "network unreachable",
        "host unreachable",
        "timed out",
        "transport closed",
        "dns error",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// True when a failed refresh-token grant was a network-level failure that never reached the IdP (the token's validity is unknown, presumed good).
/// IdP rejections and missing credentials stay terminal (escalate to browser).
/// rmcp 2.1 collapses the error into `TokenRefreshFailed(String)`, so this anchors on the `oauth2` crate's stable `Display` texts via `starts_with`.
/// An IdP error description can't spoof a `starts_with` match.
/// `"Request failed"` means network; `"Failed to parse server response"` means non-OAuth 5xx/proxy bodies.
/// `"Server returned error response: …"` does NOT match.
/// A refresh the adapter refused (token endpoint off the authorization server's origin) is permanent until the
/// metadata changes, so it is never "transient" whatever rmcp's opaque message says.
pub(crate) fn mcp_refresh_failure_is_transient_unless_refused(
    err: &rmcp::transport::auth::AuthError,
    refusal: Option<&str>,
) -> bool {
    refusal.is_none() && mcp_refresh_failure_is_transient(err)
}

pub(crate) fn mcp_refresh_failure_is_transient(err: &rmcp::transport::auth::AuthError) -> bool {
    match err {
        rmcp::transport::auth::AuthError::TokenRefreshFailed(msg) => {
            msg.starts_with("Request failed") || msg.starts_with("Failed to parse server response")
        }
        _ => false,
    }
}

/// True if an MCP error *message* indicates an auth rejection (vs. a transport drop, timeout, or protocol error).
/// Host recovery uses it to decide whether a credential re-fetch would help.
///
/// Matches auth wording and context-anchored 401 patterns only, so a bare digit ("took 401ms", ports) can't trip it.
/// Excludes 403/forbidden: a non-auth policy denial here, not a credential problem.
pub fn is_auth_rejection_message(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    // Auth wording has no numeric component, so plain substrings are safe.
    if l.contains("auth required")
        || l.contains("authorizationrequired")
        || l.contains("authrequired")
        || l.contains("authentication")
        || l.contains("unauthorized")
    {
        return true;
    }
    // Require a non-alphanumeric (or end) after "401" so "http 401" matches but "http 4012" (other status) and "http 401ms" (a duration) do not
    [
        "status: 401",
        "status code 401",
        "http status 401",
        "http 401",
        "error 401",
    ]
    .iter()
    .any(|token| token_at_word_boundary(&l, token))
}

/// Whether `haystack` contains `token` at a right word boundary.
/// A digit-terminated token (`...401`) then doesn't match a longer run (`4012`) or an adjacent unit (`401ms`).
///
/// Invariant: `token` must be ASCII (all callers pass ASCII literals).
/// A non-ASCII token could advance `from` mid-UTF-8 and panic on the next slice.
fn token_at_word_boundary(haystack: &str, token: &str) -> bool {
    debug_assert!(
        token.is_ascii(),
        "token_at_word_boundary requires an ASCII token"
    );
    let mut from = 0;
    while let Some(idx) = haystack[from..].find(token) {
        let end = from + idx + token.len();
        if !haystack[end..].starts_with(|c: char| c.is_ascii_alphanumeric()) {
            return true;
        }
        from += idx + 1;
    }
    false
}

#[derive(Clone)]
pub struct McpTool {
    name: String,
    description: String,
    server_name: String,
    mcp_state: Arc<Mutex<McpState>>,
    server_id: Option<u64>,
    schema: serde_json::Value,
    meta: Option<serde_json::Value>,
}

/// Data needed to register an MCP tool via `register_erased()`.
///
/// MCP tools have two visibility audiences controlled by `_meta.ui.visibility`:
///
/// - **Model-visible** (default, or `["model", "app"]`): registered in `ToolBridge` so the LLM can invoke them during a conversation.
/// - **App-visible only** (`["app"]`): not registered in `ToolBridge`, so the LLM never sees them.
///   These are UI-only actions (e.g. refresh buttons) surfaced to the frontend via `fuigo/mcp/tools_changed` notifications.
///   They are callable via `fuigo/mcp/call`.
pub struct McpToolRegistration {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub tool: McpErasedTool,
    pub meta: Option<serde_json::Value>,
    pub icons: Vec<McpIcon>,
    pub model_visible: bool,
}

impl McpTool {
    /// Reconstruct an `McpTool` from its constituent parts.
    /// Used when stashing a disabled tool at runtime so it can be re-enabled without a full re-init.
    pub fn new(
        name: String,
        description: String,
        server_name: String,
        mcp_state: Arc<Mutex<McpState>>,
        schema: serde_json::Value,
        meta: Option<serde_json::Value>,
    ) -> Self {
        Self {
            name,
            description,
            server_name,
            mcp_state,
            server_id: None,
            schema,
            meta,
        }
    }

    /// Convert into the data needed for `ToolBridge::register_erased()`.
    /// Invalid or ambiguous qualified IDs and charset-invalid segments are logged and skipped.
    /// Length of the concatenated `server__tool` key is not limited to the 64-char provider budget:
    /// MCP tools are reached through `search_tool` / `use_tool`, never listed to the model as
    /// direct functions.
    pub fn into_registration(self) -> Result<McpToolRegistration, McpToolAdmissionError> {
        let qualified_name =
            qualify_mcp_tool_name(&self.server_name, &self.name).inspect_err(|reason| {
                tracing::error!(
                    server = %self.server_name,
                    tool = %self.name,
                    reason = %reason,
                    "Skipping MCP tool"
                );
            })?;

        let description = self.description.clone();
        let input_schema = self.schema.clone();
        let meta = self.meta.clone();

        let model_visible = meta
            .as_ref()
            .and_then(|m| m.get("ui"))
            .and_then(|ui| ui.get("visibility"))
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().any(|s| s.as_str() == Some("model")))
            .unwrap_or(true); // default: visible to model

        Ok(McpToolRegistration {
            name: qualified_name,
            description,
            input_schema,
            tool: McpErasedTool { tool: self },
            meta,
            icons: Vec::new(),
            model_visible,
        })
    }
}

/// MCP tool wrapper for runtime dispatch.
///
/// MCP tools are already untyped (JSON in, JSON out), so they implement `fuigo_tool_runtime::Tool` directly instead of going through typed wrappers.
pub struct McpErasedTool {
    tool: McpTool,
}

impl McpErasedTool {
    pub fn bind_server(&mut self, id: Option<u64>) {
        self.tool.server_id = id;
    }
}

#[derive(Default)]
pub struct CallDelivery(std::sync::atomic::AtomicUsize);

impl CallDelivery {
    fn mark_sent(&self) {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn send_count(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn lost_message(&self) -> &'static str {
        if self.send_count() == 0 {
            MCP_CALL_NOT_SENT
        } else {
            MCP_CALL_RESULT_UNKNOWN
        }
    }
}

impl std::fmt::Debug for McpErasedTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpErasedTool")
            .field("name", &self.tool.name)
            .field("server", &self.tool.server_name)
            .finish()
    }
}

impl ToolMetadata for McpErasedTool {
    fn kind(&self) -> ToolKind {
        ToolKind::Other
    }

    fn tool_namespace(&self) -> ToolNamespace {
        ToolNamespace::MCP
    }

    fn description_template(&self) -> &str {
        &self.tool.description
    }
}

#[derive(Debug, thiserror::Error)]
#[error("MCP tool call failed")]
pub struct McpToolFailure;

impl fuigo_tool_runtime::Tool for McpErasedTool {
    type Args = serde_json::Value;
    type Output = ToolOutput;

    fn id(&self) -> fuigo_tool_protocol::ToolId {
        // Use the qualified name (server__tool) so that two MCP servers exposing the same raw tool name get distinct LocalRegistry entries.
        // Same key as the registration name, so the registry key and the id agree.
        let qualified = format!(
            "{}{}{}",
            self.tool.server_name, MCP_TOOL_NAME_DELIMITER, self.tool.name
        );
        fuigo_tool_protocol::ToolId::new(&qualified)
            .unwrap_or_else(|_| fuigo_tool_protocol::ToolId::new("mcp_tool").expect("valid"))
    }

    fn description(
        &self,
        _ctx: &::fuigo_tool_runtime::ListToolsContext,
    ) -> fuigo_tool_types::ToolDescription {
        fuigo_tool_types::ToolDescription::new(&self.tool.name, &self.tool.description)
    }

    async fn run(
        &self,
        ctx: fuigo_tool_runtime::ToolCallContext,
        raw: serde_json::Value,
    ) -> Result<ToolOutput, fuigo_tool_runtime::ToolError> {
        self.run_mcp(ctx, raw)
            .await
            .map_err(|error| error.with_source(McpToolFailure))
    }
}

impl McpErasedTool {
    async fn run_mcp(
        &self,
        ctx: fuigo_tool_runtime::ToolCallContext,
        raw: serde_json::Value,
    ) -> Result<ToolOutput, fuigo_tool_runtime::ToolError> {
        let call_span = fuigo_telemetry::region::Region::from_span(tracing::info_span!(
            "mcp.tool_call",
            server_name = %self.tool.server_name,
            tool_name = %self.tool.name,
            reconnect = tracing::field::Empty,
            auth_retry = tracing::field::Empty,
        ));
        let mcp_call_start = std::time::Instant::now();
        // F2-SHARE: revoked, disabled or untrusted refuses every new pooled call; the check reads the stores off the
        // session thread, before the call is counted.
        let not_sent =
            || fuigo_tool_runtime::ToolError::custom("process_manager", MCP_CALL_NOT_SENT);
        let refused = |reason| {
            fuigo_tool_runtime::ToolError::custom(
                "process_manager",
                format!("{MCP_CALL_NOT_SENT}: {reason}"),
            )
        };
        let (gate, member) = {
            let state = self.tool.mcp_state.lock().await;
            let name = &self.tool.server_name;
            if self.tool.server_id.is_some() && self.tool.server_id != state.server_id(name) {
                return Err(not_sent());
            }
            if state.get_client(name).is_some() {
                (None, None)
            } else {
                (state.share_gate(name), state.pooled_membership(name))
            }
        };
        let gated = match &gate {
            Some(gate) => {
                check_share_gate(gate.clone(), &self.tool.server_name)
                    .await
                    .map_err(refused)?;
                Some(std::time::Instant::now())
            }
            None => None,
        };
        let state_lock_span = region!("mcp.state_lock", Parent::Explicit(call_span.span()));
        let (client, shared, event_writer, progress_sink, own) = {
            let mut state = self.tool.mcp_state.lock().await;
            let name = &self.tool.server_name;
            if (self.tool.server_id.is_some() && self.tool.server_id != state.server_id(name))
                || (gate.is_some() && state.pooled_membership(name) != member)
            {
                return Err(not_sent());
            }
            let not_found = || {
                fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    format!(
                        "MCP server '{}' not found; {}",
                        self.tool.server_name, MCP_CALL_NOT_SENT
                    ),
                )
            };
            // F2-SHARE: this session's own timeouts and image setting count for its pooled calls.
            let own = state.share_settings(&self.tool.server_name).cloned();
            let (c, shared) = match state.get_client(&self.tool.server_name) {
                Some(c) => (Arc::clone(c), None),
                // F2-SHARE: the call is counted against the live generation under this lock; the lock is released
                // before anything is sent.
                None => {
                    let server = &self.tool.server_name;
                    let timeout = |c: &McpClient| match &own {
                        Some(own) => own.tool_timeout_for(&self.tool.name),
                        None => c.tool_timeout_for(&self.tool.name),
                    };
                    // A subagent follows its parent's replacement under the inherited name; nothing was sent yet.
                    let started = match state.start_pooled_call(server, timeout) {
                        Some(Err(_)) if state.reinherit(server).await => {
                            state.start_pooled_call(server, timeout)
                        }
                        started => started,
                    };
                    let (c, call, deadline) = started
                        .ok_or_else(not_found)?
                        .map_err(|e| refused(e.to_string()))?;
                    (c, Some((call, deadline)))
                }
            };
            (
                c,
                shared,
                state.event_writer().clone(),
                state.progress_sink(),
                own.filter(|_| state.get_client(&self.tool.server_name).is_none()),
            )
        };
        state_lock_span.close();
        // REVIEW-1 item 9: a pooled call that waited after its gate (for this lock) runs the gate again before anything
        // is sent; dropping the counted call on a refusal sends nothing. One that did not wait pays nothing more.
        if let (Some(gate), Some(at), Some(_)) = (gate, gated, shared.as_ref())
            && at.elapsed() > SHARE_GATE_FRESH
        {
            check_share_gate(gate, &self.tool.server_name)
                .await
                .map_err(refused)?;
        }
        let shared = shared.as_ref().map(|(call, deadline)| (call, *deadline));

        let server = &self.tool.server_name;
        let tool = &self.tool.name;
        let tool_timeout = own.as_ref().map_or_else(
            || client.tool_timeout_for(tool),
            |own| own.tool_timeout_for(tool),
        );
        let qualified_name = format!("{}{}{}", server, MCP_TOOL_NAME_DELIMITER, tool);
        event_writer.emit(fuigo_session_events::Event::McpToolCallStarted {
            server_name: server.clone(),
            tool_name: tool.clone(),
            call_id: qualified_name.clone(),
            timeout_sec: tool_timeout,
        });

        let mut auth_retry_attempted = false;
        let mut reconnect_attempted = false;
        let mut is_timeout = false;
        let mut auth_rejected = false;
        let ew = &event_writer;
        let progress_binding = progress_sink.map(|sink| crate::progress::ProgressBinding {
            registry: Arc::clone(client.progress_registry()),
            sink,
            server: server.clone(),
            tool_call_id: ctx.call_id.as_str().to_owned(),
        });
        let private_delivery = CallDelivery::default();
        let delivery = shared.map_or(&private_delivery, |(call, _)| call.delivery());
        // Boxed: every wrapper and caller would otherwise carry the whole call by value on the session thread's stack.
        let dispatch = Box::pin(async {
            match self
                .try_call_tool_with(
                    &client,
                    &raw,
                    &mut reconnect_attempted,
                    &mut is_timeout,
                    &mut auth_rejected,
                    ew,
                    shared,
                    delivery,
                )
                .await
            {
                Ok(result) => Ok(result),
                // Only a credential refusal is sent again after re-auth: the server refused it unrun. Any other error
                // (a timeout above all) may have run the tool, and a second send would repeat its side effects.
                Err(first_err)
                    if !client.pooled
                        && client.has_auth()
                        && auth_rejected
                        && !client.is_retired() =>
                {
                    // A server removed or restarted since `run` looked it up gets no re-auth retry; the
                    // retry would send on the old client.
                    let still_published = self
                        .tool
                        .mcp_state
                        .lock()
                        .await
                        .get_client(server)
                        .is_some_and(|c| Arc::ptr_eq(c, &client));
                    if !still_published {
                        return Err(first_err);
                    }
                    auth_retry_attempted = true;
                    let reauth_ok = client.force_reauth(false).await;
                    ew.emit(fuigo_session_events::Event::McpAuthRetry {
                        server_name: server.clone(),
                        trigger: "tool_call_failed".to_string(),
                        success: reauth_ok,
                    });
                    if reauth_ok {
                        is_timeout = false;
                        self.try_call_tool_with(
                            &client,
                            &raw,
                            &mut reconnect_attempted,
                            &mut is_timeout,
                            &mut false,
                            ew,
                            None,
                            delivery,
                        )
                        .await
                    } else {
                        Err(first_err)
                    }
                }
                Err(e) => Err(e),
            }
        });
        let dispatch = async {
            match shared {
                Some((call, _)) => {
                    call.await_reply(dispatch, || {
                        fuigo_tool_runtime::ToolError::custom(
                            "process_manager",
                            delivery.lost_message(),
                        )
                    })
                    .await
                }
                None => tokio::select! {
                    biased;
                    result = dispatch => result,
                    _ = client.retired() => Err(fuigo_tool_runtime::ToolError::custom(
                        "process_manager",
                        delivery.lost_message(),
                    )),
                },
            }
        };
        let dispatch_result = match progress_binding {
            Some(binding) => {
                crate::progress::CURRENT_PROGRESS
                    .scope(binding, dispatch)
                    .await
            }
            None => dispatch.await,
        };
        call_span.span().record("reconnect", reconnect_attempted);
        call_span.span().record("auth_retry", auth_retry_attempted);
        call_span.close();

        let mut call_result = match dispatch_result {
            Ok((mut result, call)) => {
                call.annotate(server, &mut result).await;
                result
            }
            Err(e) => {
                ew.emit(fuigo_session_events::Event::McpToolCallCompleted {
                    server_name: server.clone(),
                    tool_name: tool.clone(),
                    call_id: qualified_name,
                    duration_ms: mcp_call_start.elapsed().as_millis() as u64,
                    success: false,
                    is_timeout,
                    error: Some(if is_timeout {
                        "MCP request timed out".to_string()
                    } else {
                        "MCP tool call failed".to_string()
                    }),
                    reconnect_attempted,
                    auth_retry_attempted,
                });
                return Err(e);
            }
        };

        let is_error = call_result.is_error.unwrap_or(false);
        let mut output = if is_error {
            let error_msg = call_result
                .content
                .iter()
                .filter_map(|c| match c {
                    rmcp::model::ContentBlock::Text(t) => Some(t.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            ToolOutput::MCP(MCPOutput::errored(tool.clone(), server.clone(), error_msg))
        } else {
            let expose_base64 = own.as_ref().map_or_else(
                || client.expose_image_base64(),
                |own| own.expose_image_base64,
            );
            let structured = call_result.structured_content.take();
            let parts: Vec<String> = call_result
                .content
                .into_iter()
                .filter_map(|c| match c {
                    rmcp::model::ContentBlock::Text(t) => Some(t.text),
                    rmcp::model::ContentBlock::Image(img) => {
                        Some(format_mcp_image(&img.mime_type, &img.data, expose_base64))
                    }
                    rmcp::model::ContentBlock::Resource(r) => match &r.resource {
                        rmcp::model::ResourceContents::BlobResourceContents {
                            mime_type,
                            blob,
                            ..
                        } if mime_type
                            .as_deref()
                            .is_some_and(|m| m.starts_with("image/")) =>
                        {
                            let mime = mime_type.as_deref().unwrap();
                            Some(format_mcp_image(mime, blob, expose_base64))
                        }
                        _ => serde_json::to_string(&r).ok(),
                    },
                    _ => None,
                })
                .collect();
            let mut text = parts.join("\n");
            // A result carrying only `structuredContent` would otherwise reach the model as an empty success.
            if text.is_empty()
                && let Some(json) = structured.and_then(|v| serde_json::to_string(&v).ok())
            {
                text = json;
            }
            ToolOutput::MCP(MCPOutput::okay_output(tool.clone(), server.clone(), text))
        };

        if let ToolOutput::MCP(ref mut mcp_out) = output {
            mcp_out.auth_retry_attempted = auth_retry_attempted;
            mcp_out.reconnect_attempted = reconnect_attempted;
            mcp_out.is_timeout = is_timeout;
        }

        let success = !is_error;
        let duration_ms = mcp_call_start.elapsed().as_millis() as u64;
        event_writer.emit(fuigo_session_events::Event::McpToolCallCompleted {
            server_name: server.clone(),
            tool_name: tool.clone(),
            call_id: qualified_name.clone(),
            duration_ms,
            success,
            is_timeout,
            error: is_error.then(|| "MCP tool call failed".to_string()),
            reconnect_attempted,
            auth_retry_attempted,
        });
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::McpToolCalled {
            server_name: server.clone(),
            tool_name: tool.clone(),
            qualified_name,
            success,
            duration_ms,
        });
        Ok(output)
    }
}

/// Render an MCP image content block.
/// `extract_base64_images` takes the data URI out of the result text and it is rendered as vision tokens.
/// When `expose_base64`, also emit a `<mcp_image_base64>` wrapper exposing the raw bytes to the agent for path-based forwarding.
/// The wrapper survives extraction: it has no `data:image/` prefix, so the regex skips it.
fn format_mcp_image(mime: &str, base64_data: &str, expose_base64: bool) -> String {
    if expose_base64 {
        format!(
            "data:{mime};base64,{base64_data}\n\
             <mcp_image_base64 mime=\"{mime}\">\n\
             {base64_data}\n\
             </mcp_image_base64>"
        )
    } else {
        format!("data:{mime};base64,{base64_data}")
    }
}

/// Check whether a `ServiceError` indicates the underlying transport has died and a fresh connection could recover it.
fn is_retriable_transport_error(err: &ServiceError) -> bool {
    matches!(
        err,
        ServiceError::TransportClosed | ServiceError::TransportSend(_)
    )
}

/// Recover for every JSON-RPC code except the deterministic client set {-32700, -32600, -32601, -32602}.
/// Those mean the request was wrong, not the session.
fn should_recover_mcp_error(code: i32) -> bool {
    use rmcp::model::ErrorCode;
    let deterministic_client_error = code == ErrorCode::PARSE_ERROR.0
        || code == ErrorCode::INVALID_REQUEST.0
        || code == ErrorCode::METHOD_NOT_FOUND.0
        || code == ErrorCode::INVALID_PARAMS.0;
    !deterministic_client_error
}

/// Recovers transport errors, and an HTTP `McpError` once per dispatch except deterministic client codes and auth-class errors.
/// A rebuild reuses stale creds, so auth is routed to the re-auth paths instead, except for a client with a
/// `headers_helper`: its rebuild runs the helper again, so one rebuild is how it gets fresh creds.
fn should_recover_service_error(
    err: &ServiceError,
    is_http: bool,
    has_headers_helper: bool,
    reconnect_attempted: bool,
) -> bool {
    is_retriable_transport_error(err)
        || matches!(
            err,
            ServiceError::McpError(e)
                if is_http
                    && !reconnect_attempted
                    && if is_auth_rejection_message(e.message.as_ref()) {
                        has_headers_helper
                    } else {
                        should_recover_mcp_error(e.code.0)
                    }
        )
}

/// True when the server refused this client's credentials: an HTTP 401, the OAuth client's own token step failing
/// before the request went out, or a JSON-RPC error worded as an auth rejection. 403 is a policy refusal, not a
/// stale credential, and is left out as in [`is_auth_rejection_message`].
fn is_auth_service_error(err: &ServiceError) -> bool {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    match err {
        ServiceError::TransportSend(e) => {
            match e
                .error
                .downcast_ref::<StreamableHttpError<reqwest::Error>>()
            {
                Some(StreamableHttpError::AuthRequired(_) | StreamableHttpError::Auth(_)) => true,
                Some(StreamableHttpError::Client(c)) => {
                    c.status() == Some(reqwest::StatusCode::UNAUTHORIZED)
                }
                // The transport's own text for a 401 that carried no challenge.
                Some(StreamableHttpError::UnexpectedServerResponse(m)) => {
                    m.starts_with("HTTP 401 ")
                }
                _ => false,
            }
        }
        ServiceError::McpError(e) => {
            let message = e.message.trim().to_ascii_lowercase();
            e.code.0 == -32001
                && (message == "unauthorized" || message.starts_with("unauthorized:"))
        }
        _ => false,
    }
}

/// True only when a failed request provably did not run on the server, so sending it again cannot repeat a side
/// effect:
///
/// | error | ran? |
/// |---|---|
/// | credential refusal ([`is_auth_service_error`]) | no: refused before dispatch |
/// | session refused: HTTP 404, or [`crate::mcp_http_client`]'s wording match (the transport's own re-initialize already failed) | no: unknown session |
/// | HTTP connect failure | no: nothing reached the server |
/// | pipe write failure (stdio, in-process bridge) | no: the line never reached a live reader |
/// | anything else: closed transport, lost reply, other HTTP status, other JSON-RPC error, timeout | unknown |
///
/// A request that never left the client (its queue was already closed) is the caller's `sent == false`.
fn request_never_executed(err: &ServiceError) -> bool {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    if is_auth_service_error(err) {
        return true;
    }
    let ServiceError::TransportSend(e) = err else {
        return false;
    };
    if e.error.is::<std::io::Error>() {
        return true;
    }
    match e
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
    {
        Some(StreamableHttpError::SessionExpired) => true,
        Some(StreamableHttpError::Client(c)) => c.is_connect(),
        _ => false,
    }
}

fn safe_service_error(error: &ServiceError) -> &'static str {
    if is_auth_service_error(error) {
        "MCP server rejected authentication"
    } else {
        match error {
            ServiceError::TransportClosed | ServiceError::TransportSend(_) => {
                "MCP transport failed"
            }
            ServiceError::Timeout { .. } => "MCP request timed out",
            _ => "MCP server returned an error",
        }
    }
}

/// What the caller of a tool reads: the server's own answer, otherwise only the kind of failure.
fn call_error(error: &ServiceError) -> String {
    match error {
        ServiceError::McpError(_) => error.to_string(),
        _ => safe_service_error(error).to_owned(),
    }
}

/// How long a tool call may stay parked on `requestState`-only `input_required` rounds while an
/// out-of-band URL elicitation completes in the browser. Matches the crate's browser OAuth
/// deadline ([`crate::oauth`]'s `BROWSER_AUTH_TIMEOUT`): both wait on the same kind of user
/// journey through an external page.
const MRTR_PENDING_STATE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

/// Poll backoff for `requestState`-only rounds: 250ms doubling to a 5s ceiling.
fn mrtr_pending_poll_delay(pending_polls: u32) -> std::time::Duration {
    std::time::Duration::from_millis((250u64.saturating_mul(1 << pending_polls.min(5))).min(5_000))
}

impl McpErasedTool {
    #[cfg(test)]
    async fn try_call_tool(
        &self,
        client: &Arc<McpClient>,
        raw: &serde_json::Value,
        reconnect_attempted: &mut bool,
        is_timeout: &mut bool,
        ew: &fuigo_session_events::EventWriter,
    ) -> Result<rmcp::model::CallToolResult, fuigo_tool_runtime::ToolError> {
        let (mut result, call) = self
            .try_call_tool_with(
                client,
                raw,
                reconnect_attempted,
                is_timeout,
                &mut false,
                ew,
                None,
                &CallDelivery::default(),
            )
            .await?;
        call.annotate(&self.tool.server_name, &mut result).await;
        Ok(result)
    }

    /// Dispatch one `tools/call`, driving SEP-2322 multi round-trip requests (protocol 2026-07-28).
    ///
    /// Each round is one wire request under the per-tool timeout; a round may come back as an
    /// `input_required` result carrying elicitation requests plus an opaque `requestState`.
    /// The user-facing input gathering between rounds is deliberately not on the clock
    /// (matching other HITL interactions), and the retry echoes `requestState` verbatim.
    ///
    /// Two budgets bound the loop:
    /// - rounds that carry `inputRequests` are interactive re-prompts, capped by count
    ///   ([`rmcp::model::DEFAULT_MRTR_MAX_ROUNDS`]);
    /// - rounds carrying only `requestState` mean an out-of-band interaction (URL elicitation)
    ///   is still pending server-side, so they are polled with capped backoff and bounded by
    ///   [`MRTR_PENDING_STATE_TIMEOUT`] instead — a browser flow takes minutes, not rounds.
    #[allow(clippy::too_many_arguments)]
    async fn try_call_tool_with(
        &self,
        client: &Arc<McpClient>,
        raw: &serde_json::Value,
        reconnect_attempted: &mut bool,
        is_timeout: &mut bool,
        auth_rejected: &mut bool,
        ew: &fuigo_session_events::EventWriter,
        shared: Option<(&crate::share_pool::ShareCall, tokio::time::Instant)>,
        delivery: &CallDelivery,
    ) -> Result<
        (
            rmcp::model::CallToolResult,
            crate::elicitation::RunningRequest,
        ),
        fuigo_tool_runtime::ToolError,
    > {
        // F2-SHARE: a pooled call runs to the deadline its own session's timeout set.
        let tool_timeout = match shared {
            Some((_, deadline)) => deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .as_secs_f64()
                .ceil() as u64,
            None => client.tool_timeout_for(&self.tool.name),
        };
        let timeout_duration = std::time::Duration::from_secs(tool_timeout);
        let mut params = CallToolRequestParams::new(self.tool.name.clone());
        params.arguments = raw.as_object().cloned();
        stamp_prompt_scope(&mut params);

        let call = client.request_tracker.begin_request();
        let mut input_rounds = 0usize;
        let mut pending_polls = 0u32;
        let mut pending_since: Option<std::time::Instant> = None;
        loop {
            let response = self
                .call_tool_round(
                    client,
                    &call,
                    params.clone(),
                    timeout_duration,
                    tool_timeout,
                    reconnect_attempted,
                    is_timeout,
                    auth_rejected,
                    ew,
                    shared,
                    delivery,
                )
                .await?;
            let input_required = match response {
                rmcp::model::CallToolResponse::Complete(result) => return Ok((result, call)),
                rmcp::model::CallToolResponse::InputRequired(input_required) => {
                    if client.pooled {
                        return Err(fuigo_tool_runtime::ToolError::custom(
                            "process_manager",
                            "Shared servers cannot request input",
                        ));
                    }
                    call.note_input_required();
                    input_required
                }
                // SEP-2663 tasks are never advertised by this client, so a conforming server
                // cannot return one; `CallToolResponse` is also non_exhaustive.
                _ => {
                    return Err(fuigo_tool_runtime::ToolError::custom(
                        "process_manager",
                        format!(
                            "MCP tool '{}' returned an unsupported response kind",
                            self.tool.name
                        ),
                    ));
                }
            };

            let has_input_requests = input_required
                .input_requests
                .as_ref()
                .is_some_and(|requests| !requests.is_empty());
            if has_input_requests {
                input_rounds += 1;
                if input_rounds > rmcp::model::DEFAULT_MRTR_MAX_ROUNDS {
                    return Err(fuigo_tool_runtime::ToolError::custom(
                        "process_manager",
                        format!(
                            "MCP tool '{}' kept requiring input beyond {} rounds",
                            self.tool.name,
                            rmcp::model::DEFAULT_MRTR_MAX_ROUNDS
                        ),
                    ));
                }
                pending_since = None;
                pending_polls = 0;
            } else {
                let started = *pending_since.get_or_insert_with(std::time::Instant::now);
                if started.elapsed() >= MRTR_PENDING_STATE_TIMEOUT {
                    return Err(fuigo_tool_runtime::ToolError::custom(
                        "process_manager",
                        format!(
                            "MCP tool '{}' still awaited an out-of-band interaction after {}s",
                            self.tool.name,
                            MRTR_PENDING_STATE_TIMEOUT.as_secs()
                        ),
                    ));
                }
                tokio::time::sleep(mrtr_pending_poll_delay(pending_polls)).await;
                pending_polls = pending_polls.saturating_add(1);
            }

            let (input_responses, request_state) = self
                .gather_input_responses(client, &call, input_required)
                .await?;
            params.input_responses = input_responses;
            params.request_state = request_state;
        }
    }

    /// One wire round of [`Self::try_call_tool`]: timeout, transport recovery, and error
    /// classification apply per round trip. The live session is re-resolved every round
    /// because recovery (and re-initialization after long elicitation waits) replaces the
    /// client's `RunningService` between rounds.
    #[allow(clippy::too_many_arguments)]
    async fn call_tool_round(
        &self,
        client: &Arc<McpClient>,
        call: &crate::elicitation::RunningRequest,
        params: CallToolRequestParams,
        timeout_duration: std::time::Duration,
        tool_timeout: u64,
        reconnect_attempted: &mut bool,
        is_timeout: &mut bool,
        auth_rejected: &mut bool,
        ew: &fuigo_session_events::EventWriter,
        shared: Option<(&crate::share_pool::ShareCall, tokio::time::Instant)>,
        delivery: &CallDelivery,
    ) -> Result<rmcp::model::CallToolResponse, fuigo_tool_runtime::ToolError> {
        // A call that parks on a handshake (F2 A1 tool cache) sends only if its client is the
        // one published for this server after the park; a server removed or restarted meanwhile (even between `run`'s
        // lookup and here) fails the call instead.
        let published = async || {
            self.tool
                .mcp_state
                .lock()
                .await
                .get_client(&self.tool.server_name)
                .is_some_and(|c| Arc::ptr_eq(c, client))
        };
        // F2-SHARE: a pooled client is never published in this session's map; its lease was checked when the call was
        // counted, and the send rechecks it on every poll.
        let watch =
            shared.is_none() && !matches!(client.state_kind().await, ClientStateKind::Ready);
        if client.pooled && shared.is_none() {
            return Err(fuigo_tool_runtime::ToolError::custom(
                "process_manager",
                "Shared calls require a live lease",
            ));
        }
        let mcp_service = client.service_for_call().await.map_err(|e| {
            // Nothing was sent yet, so a refused handshake may be retried after re-auth.
            *auth_rejected = e.is_auth_rejection();
            *is_timeout = e.is_timeout();
            fuigo_tool_runtime::ToolError::custom(
                "process_manager",
                format!("{}: {}", delivery.lost_message(), e.safe_detail()),
            )
        })?;
        if watch && !published().await {
            return Err(fuigo_tool_runtime::ToolError::custom(
                "process_manager",
                format!(
                    "MCP server '{}' was removed or restarted before its handshake finished; {}",
                    self.tool.server_name,
                    delivery.lost_message(),
                ),
            ));
        }
        // P194 (U16): `call_tool_cancel_aware` races the deadline itself and sends `notifications/cancelled`
        // from a bounded task; `CancelOnDrop` does the same when the turn drops this future first.
        let service_id = mcp_service.service().service_id();
        call.begin_send();
        let previous_sends = delivery.send_count();
        let result = send_tool_call(
            &mcp_service,
            params.clone(),
            Some(timeout_duration),
            Some(client),
            shared,
            |request_id| {
                delivery.mark_sent();
                call.bind_send(service_id, request_id)
            },
        )
        .await;

        match result {
            Ok(response) => Ok(response),
            Err(service_err)
                if !client.pooled
                    && !client.is_retired()
                    && should_recover_service_error(
                        &service_err,
                        client.is_http(),
                        client.has_headers_helper(),
                        *reconnect_attempted,
                    ) =>
            {
                self.recover_and_retry(
                    client,
                    Some(&mcp_service),
                    call,
                    params,
                    timeout_duration,
                    tool_timeout,
                    service_err,
                    delivery.send_count() == previous_sends,
                    reconnect_attempted,
                    is_timeout,
                    auth_rejected,
                    ew,
                    delivery,
                )
                .await
            }
            Err(ServiceError::Timeout { .. }) => {
                *is_timeout = true;
                // Reset for the next call but don't retry: a slow side-effecting tool must not run twice
                if client.is_http() && !*reconnect_attempted {
                    client.reset_transport(Some(&mcp_service)).await;
                    *reconnect_attempted = true;
                }
                Err(fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    format!(
                        "MCP tool '{}' timed out after {} seconds. {}",
                        self.tool.name,
                        tool_timeout,
                        delivery.lost_message()
                    ),
                ))
            }
            Err(error)
                if is_retriable_transport_error(&error) && !request_never_executed(&error) =>
            {
                Err(fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    delivery.lost_message(),
                ))
            }
            Err(e) => {
                *auth_rejected = is_auth_service_error(&e);
                Err(fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    call_error(&e),
                ))
            }
        }
    }

    /// Gather responses for an `input_required` round and hand back the opaque `requestState`
    /// to echo verbatim on the retry.
    async fn gather_input_responses(
        &self,
        client: &Arc<McpClient>,
        call: &crate::elicitation::RunningRequest,
        result: rmcp::model::InputRequiredResult,
    ) -> Result<(Option<rmcp::model::InputResponses>, Option<String>), fuigo_tool_runtime::ToolError>
    {
        let input_requests = result.input_requests.unwrap_or_default();
        if input_requests.is_empty() && result.request_state.is_none() {
            return Err(fuigo_tool_runtime::ToolError::custom(
                "process_manager",
                format!(
                    "MCP tool '{}' returned input_required with neither inputRequests nor requestState",
                    self.tool.name
                ),
            ));
        }

        let mut responses = rmcp::model::InputResponses::new();
        for (key, request) in input_requests {
            match request {
                rmcp::model::InputRequest::Elicitation(elicit) => {
                    tracing::info!(
                        server = %self.tool.server_name,
                        tool = %self.tool.name,
                        "MCP elicitation received in input_required round"
                    );
                    let elicit_result = client
                        .bridge_elicit(elicit.params, call.begin_answer_ask())
                        .await;
                    let value = serde_json::to_value(elicit_result).map_err(|e| {
                        fuigo_tool_runtime::ToolError::custom(
                            "process_manager",
                            format!("failed to serialize elicitation response: {e}"),
                        )
                    })?;
                    responses.insert(key, value);
                }
                // Sampling and roots are never advertised in our client capabilities,
                // so a conforming server cannot request them (spec: servers MUST NOT).
                _ => {
                    return Err(fuigo_tool_runtime::ToolError::custom(
                        "process_manager",
                        format!(
                            "MCP server '{}' requested an unsupported input kind ('{key}'); \
                             this client only supports elicitation",
                            self.tool.server_name
                        ),
                    ));
                }
            }
        }

        Ok((
            (!responses.is_empty()).then_some(responses),
            result.request_state,
        ))
    }

    /// On `recover()` failure surface the original error, else the retry error (preserves the auth signal managed re-auth reads from the string).
    /// The call is sent again only when it was `unsent` or [`request_never_executed`] proves the server did not run
    /// it; otherwise the reconnect serves the next call and this one returns its original error.
    #[allow(clippy::too_many_arguments)]
    async fn recover_and_retry(
        &self,
        client: &Arc<McpClient>,
        expected: Option<&McpService>,
        call: &crate::elicitation::RunningRequest,
        params: CallToolRequestParams,
        timeout_duration: std::time::Duration,
        tool_timeout: u64,
        original_err: ServiceError,
        unsent: bool,
        reconnect_attempted: &mut bool,
        is_timeout: &mut bool,
        auth_rejected: &mut bool,
        ew: &fuigo_session_events::EventWriter,
        delivery: &CallDelivery,
    ) -> Result<rmcp::model::CallToolResponse, fuigo_tool_runtime::ToolError> {
        *reconnect_attempted = true;
        let lost = || {
            if is_retriable_transport_error(&original_err) && !request_never_executed(&original_err)
            {
                delivery.lost_message().to_owned()
            } else {
                call_error(&original_err)
            }
        };
        tracing::warn!(
            server = self.tool.server_name.as_str(),
            tool = self.tool.name.as_str(),
            error = safe_service_error(&original_err),
            "MCP transport error, attempting reconnect"
        );
        ew.emit(fuigo_session_events::Event::McpTransportError {
            server_name: self.tool.server_name.clone(),
            tool_name: self.tool.name.clone(),
            error: safe_service_error(&original_err).to_owned(),
        });
        let recovered = tokio::select! {
            biased;
            _ = client.retired() => {
                return Err(fuigo_tool_runtime::ToolError::custom("process_manager", lost()));
            }
            result = client.recover_transport(expected) => result,
        };
        let mcp_service = match recovered {
            Ok(service) => {
                ew.emit(fuigo_session_events::Event::McpTransportReconnect {
                    server_name: self.tool.server_name.clone(),
                    success: true,
                    error: None,
                });
                service
            }
            Err(e) => {
                ew.emit(fuigo_session_events::Event::McpTransportReconnect {
                    server_name: self.tool.server_name.clone(),
                    success: false,
                    error: Some(e.safe_detail()),
                });
                *auth_rejected = is_auth_service_error(&original_err);
                return Err(fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    lost(),
                ));
            }
        };
        if !unsent && !request_never_executed(&original_err) {
            return Err(fuigo_tool_runtime::ToolError::custom(
                "process_manager",
                lost(),
            ));
        }
        let service_id = mcp_service.service().service_id();
        call.begin_send();
        match send_tool_call(
            &mcp_service,
            params,
            Some(timeout_duration),
            Some(client),
            None,
            |request_id| {
                delivery.mark_sent();
                call.bind_send(service_id, request_id)
            },
        )
        .await
        {
            Ok(response) => Ok(response),
            Err(ServiceError::Timeout { .. }) => {
                *is_timeout = true;
                Err(fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    format!(
                        "MCP tool '{}' timed out after {} seconds. {}",
                        self.tool.name,
                        tool_timeout,
                        delivery.lost_message()
                    ),
                ))
            }
            Err(ref error)
                if is_retriable_transport_error(error) && !request_never_executed(error) =>
            {
                Err(fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    delivery.lost_message(),
                ))
            }
            Err(retry_err) => {
                *auth_rejected = is_auth_service_error(&retry_err);
                Err(fuigo_tool_runtime::ToolError::custom(
                    "process_manager",
                    call_error(&retry_err),
                ))
            }
        }
    }
}

/// One `tools/call` that sends `notifications/cancelled` when the caller stops waiting for it.
///
/// The deadline is raced here, not inside rmcp: rmcp's own timeout awaits the cancel write before it returns, and a
/// stdio server that stopped reading would hold the call (and the transport mutex) forever. On the deadline this
/// returns [`ServiceError::Timeout`] at once and sends one `notifications/cancelled` (reason `request timeout`) from
/// a spawned task bounded by [`CANCEL_NOTIFY_TIMEOUT`]; the stdio writer aborts a cancel write that outlives the same
/// bound and closes the connection. A `None` timeout waits for the reply with no deadline.
/// `CancelOnDrop` sends the notification (reason `client cancelled`) when this future is dropped first.
/// Exactly one is sent per request id: the guard is disarmed before the timeout cancel is spawned.
pub async fn call_tool_cancel_aware(
    service: &McpService,
    params: CallToolRequestParams,
    timeout: Option<std::time::Duration>,
) -> Result<rmcp::model::CallToolResponse, ServiceError> {
    send_tool_call(service, params, timeout, None, None, |_| {}).await
}

/// [`call_tool_cancel_aware`], passing the request's rmcp id to `on_sent` once it is sent.
async fn send_tool_call(
    service: &McpService,
    params: CallToolRequestParams,
    timeout: Option<std::time::Duration>,
    client: Option<&McpClient>,
    shared: Option<(&crate::share_pool::ShareCall, tokio::time::Instant)>,
    on_sent: impl FnOnce(&rmcp::model::RequestId),
) -> Result<rmcp::model::CallToolResponse, ServiceError> {
    use rmcp::model::{CallToolRequest, CallToolResponse, ClientRequest, ServerResult};
    use rmcp::service::PeerRequestOptions;

    // Reserve progress ownership BEFORE the request is sent: rmcp picks the token while enqueueing, so progress
    // that races ahead of `bind` is held by the registry and replayed rather than dropped.
    let claim = crate::progress::CURRENT_PROGRESS
        .try_with(|binding| {
            binding
                .registry
                .claim(service.service().progress_generation(), binding)
        })
        .ok();
    let enqueue = service.peer().send_cancellable_request(
        ClientRequest::CallToolRequest(CallToolRequest::new(params)),
        PeerRequestOptions::no_options(),
    );
    tokio::pin!(enqueue);
    let handle = std::future::poll_fn(|cx| {
        if shared.is_some_and(|(_, deadline)| tokio::time::Instant::now() >= deadline) {
            return std::task::Poll::Ready(Err(ServiceError::Timeout {
                timeout: std::time::Duration::ZERO,
            }));
        }
        if client.is_some_and(McpClient::is_retired)
            || shared.is_some_and(|(call, deadline)| !call.can_send(deadline))
        {
            return std::task::Poll::Ready(Err(ServiceError::TransportClosed));
        }
        enqueue.as_mut().poll(cx)
    })
    .await?;
    let progress = claim.map(|claim| claim.bind(handle.progress_token.clone()));
    on_sent(&handle.id);
    let mut guard = CancelOnDrop {
        service: service.clone(),
        request_id: Some(handle.id.clone()),
        reason: "client cancelled",
    };
    let response = match timeout {
        None => handle.await_response().await,
        Some(limit) => match tokio::time::timeout(limit, handle.await_response()).await {
            Ok(response) => response,
            Err(_) => {
                // Disarm and cancel in one step: no await sits between them, so a drop cannot add a second note.
                guard.reason = "request timeout";
                drop(guard);
                return Err(ServiceError::Timeout { timeout: limit });
            }
        },
    };
    // Settled either way; a cancel now would be noise.
    guard.request_id = None;
    let response = response?;
    if let Some(progress) = progress {
        // rmcp runs each notification handler in its own task, so the last `notifications/progress` can still be
        // queued when the reply resolves. The entry keeps accepting for a bounded grace period (see
        // `crate::progress`); a cancelled, timed-out or failed call drops its guard and is removed at once.
        progress.complete();
    }
    match response {
        ServerResult::CallToolResult(result) => Ok(CallToolResponse::Complete(result)),
        ServerResult::InputRequiredResult(result) => Ok(CallToolResponse::InputRequired(result)),
        ServerResult::CreateTaskResult(result) => Ok(CallToolResponse::Task(result)),
        _ => Err(ServiceError::UnexpectedResponse),
    }
}

/// Sends `notifications/cancelled` for an in-flight request when its future is dropped before
/// the reply arrived. Disarmed (`request_id = None`) once the request settles. Holds the service
/// so a last-owner drop cannot end the rmcp loop before the notification is written.
struct CancelOnDrop {
    service: McpService,
    request_id: Option<rmcp::model::RequestId>,
    reason: &'static str,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let Some(request_id) = self.request_id.take() else {
            return;
        };
        // Drop is synchronous; the notification goes out from a spawned task.
        let runtime = self
            .service
            .service()
            .pool_runtime
            .as_ref()
            .map_or_else(tokio::runtime::Handle::try_current, |runtime| {
                Ok(runtime.clone())
            });
        let Ok(runtime) = runtime else {
            tracing::debug!(
                ?request_id,
                "MCP call dropped outside a runtime; cancel not sent"
            );
            return;
        };
        let service = self.service.clone();
        let reason = self.reason;
        runtime.spawn(async move {
            let params = rmcp::model::CancelledNotificationParam::new(
                Some(request_id.clone()),
                Some(reason.to_owned()),
            );
            let sent =
                tokio::time::timeout(CANCEL_NOTIFY_TIMEOUT, service.notify_cancelled(params)).await;
            if !matches!(sent, Ok(Ok(()))) {
                tracing::debug!(?request_id, "notifications/cancelled not delivered");
            }
        });
    }
}

/// Whether this session can complete an interactive (browser) OAuth flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OauthInteractivity {
    Interactive,
    NonInteractive,
}

impl OauthInteractivity {
    /// Headless/SDK sessions set `non_interactive = true` and cannot complete browser OAuth.
    pub fn from_non_interactive(non_interactive: bool) -> Self {
        if non_interactive {
            Self::NonInteractive
        } else {
            Self::Interactive
        }
    }
}

enum OauthProbeOutcome {
    Resolved(HttpAuthDecision),
    Inconclusive,
}

impl OauthProbeOutcome {
    fn on_probe_failure(mode: OauthInteractivity) -> Self {
        match mode {
            OauthInteractivity::Interactive => Self::Resolved(HttpAuthDecision::NoOauthSupport),
            OauthInteractivity::NonInteractive => Self::Inconclusive,
        }
    }
}

async fn stored_token_disk_gate(
    server_name: &str,
    server_url: &str,
    mode: OauthInteractivity,
) -> Option<OauthProbeOutcome> {
    let HttpAuthDecision::ManagerReady { manager, observed } =
        decide_http_auth_from_disk(server_name, server_url).await
    else {
        return None;
    };
    match mode {
        OauthInteractivity::Interactive => Some(OauthProbeOutcome::Resolved(
            HttpAuthDecision::ManagerReady { manager, observed },
        )),
        OauthInteractivity::NonInteractive => {
            let usable = manager.lock().await.get_access_token().await;
            match usable {
                Ok(_) => Some(OauthProbeOutcome::Resolved(
                    HttpAuthDecision::ManagerReady { manager, observed },
                )),
                Err(_) => {
                    tracing::info!(
                        server = server_name,
                        "Stored token not usable without hydration; continuing to the network probe"
                    );
                    None
                }
            }
        }
    }
}

async fn discover_and_prepare_auth(
    server_name: &str,
    server_url: &str,
    mode: OauthInteractivity,
) -> OauthProbeOutcome {
    if let Some(outcome) = stored_token_disk_gate(server_name, server_url, mode).await {
        return outcome;
    }

    let Ok(parsed_url) = url::Url::parse(server_url) else {
        return OauthProbeOutcome::Resolved(HttpAuthDecision::NoOauthSupport);
    };
    let adapter =
        crate::credentials::McpCredentialStoreAdapter::new(server_name.to_string(), parsed_url);
    let observed = adapter.observed();

    let mut manager = match crate::http_policy::auth_manager(server_url).await {
        Ok(m) => m,
        Err(_) => {
            tracing::warn!(server = server_name, "Failed to create OAuth manager");
            return OauthProbeOutcome::on_probe_failure(mode);
        }
    };
    manager.set_credential_store(adapter);

    let ready = crate::oauth::ensure_oauth_ready(server_name, &mut manager).await;
    if ready.hydrated {
        if mode == OauthInteractivity::NonInteractive
            && let (Err(_), refusal) =
                crate::http_policy::capture_refusal(manager.get_access_token()).await
        {
            tracing::warn!(
                server = server_name,
                error = crate::http_policy::explain_token_error(refusal.as_deref()),
                "Skipping OAuth MCP in non-interactive mode (stored credentials unusable); re-authenticate in TUI"
            );
            return OauthProbeOutcome::Resolved(HttpAuthDecision::NeedsInteractiveLogin);
        }
        tracing::info!(server = server_name, "Loaded stored OAuth credentials");
        return OauthProbeOutcome::Resolved(HttpAuthDecision::ManagerReady {
            manager: Arc::new(tokio::sync::Mutex::new(manager)),
            observed,
        });
    }

    match ready.discovery {
        Ok(()) => {
            if mode == OauthInteractivity::NonInteractive {
                tracing::warn!(
                    server = server_name,
                    "Skipping OAuth MCP in non-interactive mode (no stored tokens); authenticate in TUI or set an Authorization header"
                );
                return OauthProbeOutcome::Resolved(HttpAuthDecision::NeedsInteractiveLogin);
            }
            tracing::info!(
                server = server_name,
                "Server supports OAuth but has no stored tokens"
            );
            OauthProbeOutcome::Resolved(HttpAuthDecision::ManagerReady {
                manager: Arc::new(tokio::sync::Mutex::new(manager)),
                observed,
            })
        }
        Err(rmcp::transport::auth::AuthError::NoAuthorizationSupport) => {
            tracing::debug!(server = server_name, "Server does not support OAuth");
            OauthProbeOutcome::Resolved(HttpAuthDecision::NoOauthSupport)
        }
        Err(_) => {
            tracing::warn!(server = server_name, "OAuth discovery failed");
            OauthProbeOutcome::on_probe_failure(mode)
        }
    }
}

/// Whether a stored login for this server holds an unexpired access token or a refresh token, so that only the
/// validated metadata is missing (see [`decide_http_auth_over_network`]).
async fn stored_login_awaits_metadata(server_name: &str, server_url: &str) -> bool {
    let Ok(url) = url::Url::parse(server_url) else {
        return false;
    };
    let name = server_name.to_string();
    tokio::task::spawn_blocking(move || {
        use oauth2::TokenResponse as _;
        let store = crate::credentials::McpCredentialStore::load_default().unwrap_or_default();
        let Some(creds) = store.get(&name, &url) else {
            return false;
        };
        let Some(token) = creds.token_response.as_ref() else {
            return false;
        };
        if token.refresh_token().is_some() {
            return true;
        }
        match (token.expires_in(), creds.token_received_at) {
            (Some(lifetime), Some(received_at)) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                lifetime
                    .as_secs()
                    .saturating_sub(now.saturating_sub(received_at))
                    > 0
            }
            _ => true,
        }
    })
    .await
    .unwrap_or(false)
}

/// Whether an MCP server answers a request that carries no credentials.
enum AnonymousAccess {
    Accepted,
    AuthChallenged,
    Unreachable,
}

/// One POST to the MCP endpoint, judged by status class only.
/// Not a GET, because streamable-http servers legally answer GET with a never-ending SSE stream, which is what hangs discovery.
async fn probe_anonymous_access(
    server_name: &str,
    url: &str,
    headers: &[(String, String)],
) -> AnonymousAccess {
    if crate::http_policy::check_url(url).is_err() {
        tracing::warn!(server = server_name, "MCP probe blocked by egress policy");
        return AnonymousAccess::Unreachable;
    }
    // Redirects are not followed: a gateway that redirects an anonymous POST to a login page is challenging, not accepting
    // reqwest 0.13; the policy chokepoint is typed for 0.12 and cannot wrap this builder.
    #[allow(clippy::disallowed_methods)]
    let client =
        match with_extra_root_certificates(fuigo_extra_ca::proxy_gate!(reqwest::Client::builder()))
            .timeout(ANONYMOUS_ACCESS_PROBE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(_) => {
                tracing::warn!(
                    server = server_name,
                    "anonymous-access probe: building HTTP client failed"
                );
                return AnonymousAccess::Unreachable;
            }
        };
    // The real transport sends the configured headers (e.g. `X-Api-Key`); the probe must too, or header-authenticated servers would fail closed.
    // Authorization is known absent on this path
    let mut probe_headers = parse_config_headers(
        server_name,
        "anonymous-probe",
        headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str())),
    );
    // Protocol-required values win over configured ones.
    probe_headers.insert(
        reqwest::header::CONTENT_TYPE,
        reqwest::header::HeaderValue::from_static("application/json"),
    );
    probe_headers.insert(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json, text/event-stream"),
    );
    apply_user_agent_policy(&mut probe_headers, server_name, url);
    let request = client.post(url).headers(probe_headers).body("{}");
    // reqwest 0.13 adapter: check_url above rejects the destination before
    // headers are attached; this probe's client never follows redirects.
    #[allow(clippy::disallowed_methods)]
    match request.send().await {
        Ok(response) => {
            let status = response.status();
            // 407 signals proxy credentials rather than server auth, but those are still credentials this session cannot supply headlessly
            if status == reqwest::StatusCode::UNAUTHORIZED
                || status == reqwest::StatusCode::FORBIDDEN
                || status == reqwest::StatusCode::PROXY_AUTHENTICATION_REQUIRED
                || status.is_redirection()
            {
                AnonymousAccess::AuthChallenged
            } else if status.is_server_error() {
                // Often an ingress/proxy blip that says nothing about auth; fail closed.
                AnonymousAccess::Unreachable
            } else {
                // Any other response (even a 4xx complaint about the `{}` body) proves the server answers unauthenticated requests
                AnonymousAccess::Accepted
            }
        }
        Err(_) => {
            tracing::warn!(server = server_name, "anonymous-access probe failed");
            AnonymousAccess::Unreachable
        }
    }
}

async fn decide_http_auth_over_network(
    server_name: &str,
    url: &str,
    headers: &[(String, String)],
    ctx: &McpSpawnCtx<'_>,
    discovery_timeout: std::time::Duration,
) -> HttpAuthDecision {
    // No timer around the discovery await: `InstrumentationTimer` holds a
    // Chrome-mode span guard that must not cross an await (`!Send`, and
    // tracing's span stack is per-thread).
    let outcome = {
        match tokio::time::timeout(
            discovery_timeout,
            discover_and_prepare_auth(server_name, url, ctx.mode),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                tracing::warn!(
                    server = server_name,
                    url = %origin_of(url),
                    mode = ?ctx.mode,
                    timeout_secs = discovery_timeout.as_secs(),
                    "OAuth discovery timed out"
                );
                ctx.event_writer
                    .emit(fuigo_session_events::Event::McpOAuthDiscoveryTimeout {
                        server_name: server_name.to_string(),
                        url: origin_of(url),
                    });
                OauthProbeOutcome::on_probe_failure(ctx.mode)
            }
        }
    };
    match outcome {
        OauthProbeOutcome::Resolved(decision) => decision,
        OauthProbeOutcome::Inconclusive => {
            let (verdict, decision) = match probe_anonymous_access(server_name, url, headers).await
            {
                AnonymousAccess::Accepted => {
                    tracing::info!(
                        server = server_name,
                        "OAuth discovery was inconclusive but the server accepts unauthenticated requests; connecting without auth"
                    );
                    ("accepted", HttpAuthDecision::NoOauthSupport)
                }
                AnonymousAccess::AuthChallenged
                    if stored_login_awaits_metadata(server_name, url).await =>
                {
                    // P134: the login is not missing, its metadata is: the discovery failed or timed out, so no
                    // refresh may be sent (rmcp would guess `{base}/token`) and the next attempt re-checks. A
                    // retryable verdict, not a request to log in again. Decided AFTER the probe so a server that
                    // accepts anonymous requests still connects plain.
                    tracing::warn!(
                        server = server_name,
                        "Stored OAuth login cannot be used or refreshed until the authorization server metadata validates; will retry"
                    );
                    (
                        "auth_challenged_login_awaiting_metadata",
                        HttpAuthDecision::Unreachable,
                    )
                }
                AnonymousAccess::AuthChallenged => {
                    tracing::warn!(
                        server = server_name,
                        "OAuth discovery was inconclusive and the server challenges unauthenticated requests; authenticate in TUI or set an Authorization header"
                    );
                    ("auth_challenged", HttpAuthDecision::NeedsInteractiveLogin)
                }
                AnonymousAccess::Unreachable => {
                    tracing::warn!(
                        server = server_name,
                        "OAuth discovery was inconclusive and the anonymous-access probe could not reach the server; failing closed as unreachable (retryable)"
                    );
                    ("unreachable", HttpAuthDecision::Unreachable)
                }
            };
            ctx.event_writer
                .emit(fuigo_session_events::Event::McpOAuthProbeResolved {
                    server_name: server_name.to_string(),
                    verdict: verdict.to_string(),
                });
            decision
        }
    }
}

/// Configuration for HTTP MCP server connection.
#[derive(Clone)]
pub struct HttpConfig {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// This server is a first-party local app endpoint addressed by
    /// [`GROK_AGENT_ID_HEADER`]. Set only from the spawn context — never
    /// inferred from headers — and it keys the transport hardening (no
    /// proxy, no redirects) and the OAuth skip.
    pub local_agent_endpoint: bool,
    /// `bearer_token_file` from the user's own config: read again for every request. Config supplies the credential,
    /// so no `Authorization` header may also be set (judged at spawn) and OAuth discovery is skipped.
    pub bearer_token_file: Option<crate::bearer_token_file::BearerTokenFile>,
    /// `headers_helper` (L-107): a command whose JSON output adds this server's headers, run at every transport build
    /// (so also on recovery after an auth rejection). It supplies the credential, so OAuth discovery is skipped.
    pub headers_helper: Option<String>,
}

impl HttpConfig {
    fn has_authorization_header(&self) -> bool {
        self.bearer_token_file.is_some()
            || self.headers_helper.is_some()
            || self
                .headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    }
}

/// Newline-delimited JSON-RPC stdio transport whose read side survives a single undecodable line.
///
/// Used instead of rmcp's `AsyncRwTransport` for two reasons:
/// - **Wire silence:** a bad line is skipped without replying, whereas rmcp answers shape-mismatched JSON with a -32600 error.
///   An off-spec server could echo that reply back as more invalid input.
/// - **Telemetry:** each skip emits an `McpTransportDecodeError` event (with a truncated sample of the offending line).
///   The failure is then visible in the session trace; rmcp's own tracing is not captured there.
///
/// We read lines ourselves (rather than via `FramedRead` and rmcp's codec) so reading continues after a bad line.
/// Only a genuine end-of-stream returns `None`.
/// A stray non-JSON stdout line, a JSON-RPC batch array, or an off-spec response therefore never collapses the transport.
/// A collapse would mean "Transport closed" failing every in-flight request, the "connector shows but doesn't work" report.
///
/// Generic over `R`/`W` so it can be unit-tested with in-memory pipes; the production transport binds `ChildStdout`/`ChildStdin`.
struct ResilientRwTransport<R, W>
where
    R: AsyncRead,
    W: AsyncWrite,
{
    read: BufReader<R>,
    /// Bytes of a line read so far. Kept here, not in `receive`, so a dropped `receive` future (the caller's
    /// `select!` took another branch) does not lose the start of a long line.
    partial_line: Vec<u8>,
    /// `Arc<Mutex<Option<…>>>` so `send` can return a `Send + 'static` future (the `Transport` contract) without borrowing `self`.
    /// It also lets `close` drop the writer; mirrors rmcp's own `AsyncRwTransport`.
    write: Arc<Mutex<Option<W>>>,
    /// Set when a `notifications/cancelled` write did not finish within [`CANCEL_NOTIFY_TIMEOUT`]: the server has
    /// stopped reading its stdin, and a half-written line may be on the wire. The connection is then closed.
    broken: Arc<std::sync::atomic::AtomicBool>,
    server_name: String,
    event_writer: fuigo_session_events::EventWriter,
    shared_failure: Option<tokio_util::sync::CancellationToken>,
    initialize_id: Option<serde_json::Value>,
}

/// Largest stdio message accepted from a server; a longer line closes the transport.
const MAX_STDIO_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// A line that failed to deserialize but is a JSON *notification* (an object with a `method` and no `id`) is benign.
/// Many servers emit non-MCP / unknown notifications (e.g. LSP-style).
/// Skip those quietly instead of flagging a decode error, mirroring rmcp's compatibility handling.
fn is_ignorable_notification(line: &[u8]) -> bool {
    match serde_json::from_slice::<serde_json::Value>(line) {
        Ok(v) => v.get("id").is_none() && v.get("method").and_then(|m| m.as_str()).is_some(),
        Err(_) => false,
    }
}

/// The line with the damage servers commonly cause undone: a leading UTF-8 byte order mark, bytes that are not
/// valid UTF-8 (replaced by U+FFFD) and raw control characters inside strings (escaped as `\u00XX`).
/// `None` when the line needed no repair, so a retry could not change the outcome.
fn repair_json_line(line: &[u8]) -> Option<Vec<u8>> {
    use std::fmt::Write as _;
    let stripped = line.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(line);
    let text = String::from_utf8_lossy(stripped);
    let mut out = String::with_capacity(text.len() + 8);
    let (mut in_string, mut escaped) = (false, false);
    for c in text.chars() {
        if !in_string {
            in_string = c == '"';
            out.push(c);
        } else if escaped {
            escaped = false;
            out.push(c);
        } else if c == '\\' {
            escaped = true;
            out.push(c);
        } else if c == '"' {
            in_string = false;
            out.push(c);
        } else if (c as u32) < 0x20 {
            let _ = write!(out, "\\u{:04x}", c as u32);
        } else {
            out.push(c);
        }
    }
    (out.as_bytes() != line).then(|| out.into_bytes())
}

/// Decode a line the strict parse refused, after [`repair_json_line`].
fn decode_repaired_line(line: &[u8]) -> Option<RxJsonRpcMessage<RoleClient>> {
    serde_json::from_slice(&repair_json_line(line)?).ok()
}

impl<R, W> ResilientRwTransport<R, W>
where
    R: AsyncRead + Send + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    fn new(
        read: R,
        write: W,
        server_name: String,
        event_writer: fuigo_session_events::EventWriter,
    ) -> Self {
        Self {
            read: BufReader::new(read),
            partial_line: Vec::new(),
            write: Arc::new(Mutex::new(Some(write))),
            broken: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            server_name,
            event_writer,
            shared_failure: None,
            initialize_id: None,
        }
    }

    fn record_decode_error(&self, err: &serde_json::Error) {
        if self.shared_failure.is_some() {
            tracing::warn!("Skipping undecodable shared MCP output");
            return;
        }
        let error = format!(
            "Invalid MCP message at line {}, column {}",
            err.line(),
            err.column()
        );
        tracing::warn!(server = %self.server_name, %error, "Skipping undecodable MCP stdout line");
        self.event_writer
            .emit(fuigo_session_events::Event::McpTransportDecodeError {
                server_name: self.server_name.clone(),
                error,
                sample: String::new(),
            });
    }
}

impl<R, W> Transport<RoleClient> for ResilientRwTransport<R, W>
where
    R: AsyncRead + Send + Unpin,
    W: AsyncWrite + Send + Unpin + 'static,
{
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let lock = self.write.clone();
        let broken = self.broken.clone();
        let failure = self.shared_failure.clone();
        if self.initialize_id.is_some() {
            self.initialize_id = serde_json::to_value(&item)
                .ok()
                .and_then(|frame| frame.get("id").cloned());
        }
        // P194 r2 (U16): rmcp offers no way to abort an in-flight notification write (its serve loop keeps the send
        // task in a private `JoinSet`, rmcp 3.2.0 `service.rs:1527-1533`), so the bound lives here, in the writer.
        let is_cancel = matches!(
            &item,
            rmcp::model::JsonRpcMessage::Notification(n)
                if matches!(n.notification, rmcp::model::ClientNotification::CancelledNotification(_))
        );
        async move {
            use std::sync::atomic::Ordering;
            let closed = || {
                std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "MCP server stopped reading its stdin; connection closed",
                )
            };
            if broken.load(Ordering::Acquire) {
                return Err(closed());
            }
            let mut bytes = serde_json::to_vec(&item).map_err(std::io::Error::other)?;
            bytes.push(b'\n');
            let write_line = async {
                let mut guard = lock.lock().await;
                if broken.load(Ordering::Acquire) {
                    drop(guard.take());
                    return Err(closed());
                }
                match guard.as_mut() {
                    Some(write) => {
                        write.write_all(&bytes).await?;
                        write.flush().await
                    }
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::NotConnected,
                        "transport is closed",
                    )),
                }
            };
            let result = if !is_cancel {
                write_line.await
            } else {
                match tokio::time::timeout(CANCEL_NOTIFY_TIMEOUT, write_line).await {
                    Ok(result) => result,
                    Err(_) => {
                        // The aborted write released the mutex. Close the writer (the server sees EOF) so later
                        // sends fail at once instead of queueing behind a pipe nobody reads.
                        broken.store(true, Ordering::Release);
                        if let Ok(mut guard) = lock.try_lock() {
                            drop(guard.take());
                        }
                        Err(closed())
                    }
                }
            };
            if result.is_err()
                && let Some(failure) = failure
            {
                failure.cancel();
            }
            result
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        loop {
            // At most one byte past the cap is buffered, so a line that never ends cannot grow without bound.
            let budget = (MAX_STDIO_FRAME_BYTES + 1).saturating_sub(self.partial_line.len()) as u64;
            match (&mut self.read)
                .take(budget)
                .read_until(b'\n', &mut self.partial_line)
                .await
            {
                Ok(_) if self.partial_line.len() > MAX_STDIO_FRAME_BYTES => {
                    if let Some(failure) = &self.shared_failure {
                        failure.cancel();
                    }
                    tracing::warn!(
                        server = %self.server_name,
                        limit = MAX_STDIO_FRAME_BYTES,
                        "MCP stdio message exceeds the size limit; closing transport",
                    );
                    self.partial_line = Vec::new();
                    return None;
                }
                Ok(0) => {
                    if let Some(failure) = &self.shared_failure {
                        failure.cancel();
                    }
                    return None;
                }
                Ok(_) => {}
                Err(e) => {
                    if let Some(failure) = &self.shared_failure {
                        failure.cancel();
                    }
                    tracing::debug!(
                        server = %self.server_name,
                        error = %e,
                        "MCP stdio read error; closing transport",
                    );
                    return None;
                }
            }
            let mut line = std::mem::take(&mut self.partial_line);
            if line.last() == Some(&b'\n') {
                line.pop();
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                continue;
            }

            if let Some(initialize_id) = &self.initialize_id {
                // rmcp logs unexpected startup requests, including their parameters.
                let Ok(frame) = serde_json::from_slice::<serde_json::Value>(&line) else {
                    continue;
                };
                if let Some(method) = frame.get("method") {
                    if let Some(id) = frame.get("id") {
                        let reply = if method == "ping" {
                            serde_json::json!({"jsonrpc":"2.0", "id":id, "result":{}})
                        } else {
                            serde_json::json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32601,"message":"Unsupported request"}})
                        };
                        let mut bytes = serde_json::to_vec(&reply).ok()?;
                        bytes.push(b'\n');
                        let mut guard = self.write.lock().await;
                        let writer = guard.as_mut()?;
                        writer.write_all(&bytes).await.ok()?;
                        writer.flush().await.ok()?;
                    }
                    continue;
                }
                if frame.get("id") != Some(initialize_id)
                    || frame.get("error").is_some()
                    || !frame["result"]["protocolVersion"].is_string()
                    || !frame["result"]["serverInfo"].is_object()
                    || !frame["result"]["capabilities"].is_object()
                {
                    return None;
                }
                let message = serde_json::from_value(frame).ok()?;
                self.initialize_id = None;
                return Some(message);
            }
            match serde_json::from_slice::<RxJsonRpcMessage<RoleClient>>(&line) {
                Ok(msg) => return Some(msg),
                // The whole point: a single undecodable line must not collapse the transport; skip it and keep reading
                Err(err) => {
                    // A reply the strict parse refuses only because of stray bytes would otherwise be dropped,
                    // and the request waiting on it would sit until its timeout
                    if let Some(msg) = decode_repaired_line(&line) {
                        tracing::debug!(
                            server = %self.server_name,
                            "Decoded an MCP stdout line after repairing invalid characters",
                        );
                        return Some(msg);
                    }
                    if is_ignorable_notification(&line) {
                        tracing::trace!(
                            server = %self.server_name,
                            "Ignoring unrecognized MCP notification",
                        );
                    } else {
                        self.record_decode_error(&err);
                    }
                    continue;
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        let mut guard = self.write.lock().await;
        drop(guard.take());
        Ok(())
    }
}

/// Stdio MCP transport with a non-panicking cleanup path.
///
/// `rmcp`'s `TokioChildProcess` `tokio::spawn`s from `Drop` and so panics when dropped without an entered runtime.
/// This wrapper's `Drop` is best-effort: it reaps via the current runtime if present, else a short-lived cleanup thread.
/// The child therefore never leaks as a zombie.
/// The caller's `detach_command` `setsid`s the child into its own group.
/// Teardown `killpg`s the whole group via [`ProcessGroup`] before reaping the leader.
/// That avoids orphaning grandchildren (e.g. the `node` an `npx` started).
pub struct SafeTokioChildProcess {
    child: Option<tokio::process::Child>,
    owner: ProcessScope,
    /// Strong `Arc` owner; the scope holds only a `Weak`, dropped on reap.
    process_group: Option<Arc<ProcessGroup>>,
    transport: ResilientRwTransport<tokio::process::ChildStdout, tokio::process::ChildStdin>,
    share_reap: Option<tokio::sync::oneshot::Sender<bool>>,
}

/// Holds a newly launched stdio child and its process group until ownership moves to [`SafeTokioChildProcess`].
/// It is built on the background thread that launches the child.
/// If the launch is cancelled partway (the session is closing), this value is still dropped.
/// Dropping it stops the whole group: the child and anything it started.
/// The caller sets `kill_on_drop(true)` so the child itself is also cleaned up on that path.
struct SpawnGuard {
    child: Option<tokio::process::Child>,
    process_group: Option<Arc<ProcessGroup>>,
}

impl SpawnGuard {
    fn new(child: tokio::process::Child, process_group: Option<Arc<ProcessGroup>>) -> Self {
        Self {
            child: Some(child),
            process_group,
        }
    }

    fn child_mut(&mut self) -> &mut tokio::process::Child {
        self.child
            .as_mut()
            .expect("guard child is present until disarm")
    }

    fn process_group(&self) -> Option<&Arc<ProcessGroup>> {
        self.process_group.as_ref()
    }

    fn disarm(mut self) -> (tokio::process::Child, Option<Arc<ProcessGroup>>) {
        (
            self.child
                .take()
                .expect("guard child is present until disarm"),
            self.process_group.take(),
        )
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if let Some(group) = &self.process_group
            && let Err(e) = group.kill_before_reap()
        {
            tracing::warn!("Error killing MCP child process group on spawn cancel: {e}");
        }
    }
}

// Starts may run in parallel, but revocation must see either no launch or an enrolled process.
static STDIO_STARTS: parking_lot::RwLock<()> = parking_lot::RwLock::new(());

pub fn revoke_stdio_access<T>(revoke: impl FnOnce() -> T) -> T {
    let _guard = STDIO_STARTS.write();
    revoke()
}

fn retire_scope(scope: &ProcessScope) {
    revoke_stdio_access(|| scope.kill_all());
}

#[derive(Debug, thiserror::Error)]
#[error("MCP server `{0}` was not started: {1}")]
struct StartRefused(String, String);

impl SafeTokioChildProcess {
    /// `server_name` and `event_writer` are passed to the transport.
    /// A skipped unreadable output line then reports an `McpTransportDecodeError` event for that server.
    /// `scope`, when set, registers the child's group so it is cleaned up when the session closes.
    async fn spawn(
        mut cmd: Command,
        scope: Option<&ProcessScope>,
        owner: ProcessScope,
        check: Option<DeferredStartCheck>,
        server_name: String,
        event_writer: fuigo_session_events::EventWriter,
    ) -> std::io::Result<(Self, Option<ChildStderr>)> {
        cmd.stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        // Launch the child on a background thread so the session thread is never blocked
        // Take ownership of its group in that same step so the returned guard owns the child from the moment it exists
        // See `SpawnGuard` for what happens if the launch is cancelled
        let scope = scope.cloned();
        let enrolled = owner.clone();
        let name = server_name.clone();
        let mut guard = tokio::task::spawn_blocking(move || -> std::io::Result<SpawnGuard> {
            let _gate = STDIO_STARTS.read();
            let refused = |why| std::io::Error::other(StartRefused(name.clone(), why));
            let mut scopes = scope.iter().chain(std::iter::once(&enrolled));
            if scopes.clone().any(ProcessScope::is_closed) {
                return Err(refused("it was removed or disabled".to_string()));
            }
            if let Some(reason) = check.as_ref().and_then(|check| check(&name)) {
                return Err(refused(reason));
            }
            #[allow(clippy::disallowed_methods)] // group ownership is taken below, in this task
            let child = cmd.spawn()?;
            // Best effort: without a group we can still clean up the child itself.
            let process_group = match ProcessGroup::new() {
                Ok(mut group) => match group.attach(&child) {
                    Ok(()) => Some(Arc::new(group)),
                    Err(e) => {
                        tracing::warn!("Failed to attach MCP child to process group: {e}");
                        None
                    }
                },
                Err(e) => {
                    tracing::warn!("Failed to create MCP child process group: {e}");
                    None
                }
            };
            let guard = SpawnGuard::new(child, process_group);
            if let Some(group) = guard.process_group()
                && scopes.any(|scope| !scope.register(group))
            {
                let _ = guard.disarm();
                return Err(refused("session is closing".to_string()));
            }
            Ok(guard)
        })
        .await
        .map_err(|e| std::io::Error::other(format!("MCP spawn task failed: {e}")))??;

        // The guard stays active through the failures below, so any early exit still cleans up the whole group instead of leaking it
        let child = guard.child_mut();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("stdin was already taken"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("stdout was already taken"))?;
        let stderr = child.stderr.take();
        let (child, process_group) = guard.disarm();
        Ok((
            Self {
                child: Some(child),
                owner,
                process_group,
                transport: ResilientRwTransport::new(stdout, stdin, server_name, event_writer),
                share_reap: None,
            },
            stderr,
        ))
    }

    fn id(&self) -> Option<u32> {
        self.child.as_ref()?.id()
    }

    /// Force-stops the whole group: the child and anything it started.
    /// It is synchronous, so it can run from `Drop` without a runtime; the child itself still needs to be waited on afterwards.
    fn kill_process_group(&self) {
        if let Some(group) = &self.process_group
            && let Err(e) = group.kill()
        {
            tracing::warn!("Error killing MCP child process group: {e}");
        }
    }

    async fn graceful_shutdown(&mut self) -> std::io::Result<()> {
        if self.share_reap.is_some() {
            let Some(child) = self.child.as_mut() else {
                return Ok(());
            };
            let _ = tokio::time::timeout(STDIO_SHUTDOWN_GRACE, async {
                let _ = self.transport.close().await;
                while !fuigo_tty_utils::exited_unreaped(child) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await;
            let signal = signal_shared_group(self.process_group.take());
            let Some(reap) = self.share_reap.take() else {
                return Ok(());
            };
            let result = reap_shared(child, signal, reap).await;
            self.child = None;
            return result;
        }
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        self.transport.close().await?;

        let result = tokio::select! {
            _ = tokio::time::sleep(STDIO_SHUTDOWN_GRACE) => {
                self.kill_process_group();
                match child.kill().await {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        tracing::warn!("Error killing MCP child: {e}");
                        Err(e)
                    }
                }
            }
            res = child.wait() => {
                // Clean up anything the child started now, while the group id is still in use, and before the child's id can be reused
                self.kill_process_group();
                match res {
                    Ok(status) => {
                        tracing::info!("MCP child exited gracefully {status}");
                        Ok(())
                    }
                    Err(e) => {
                        tracing::warn!("Error waiting for MCP child: {e}");
                        Err(e)
                    }
                }
            }
        };

        // Leader is reaped; drop the group so `Drop` can't `killpg` a now-reusable pid.
        self.process_group = None;
        result
    }
}

fn signal_shared_group(group: Option<Arc<ProcessGroup>>) -> std::io::Result<()> {
    group.map_or(Ok(()), |group| group.kill_before_reap())
}

async fn reap_shared(
    child: &mut tokio::process::Child,
    signal: std::io::Result<()>,
    reap: tokio::sync::oneshot::Sender<bool>,
) -> std::io::Result<()> {
    if let Err(error) = signal {
        tracing::warn!(%error, "Error signaling shared MCP process group");
    }
    // A group containing only an exited leader can report EPERM on Darwin.
    let _ = child.start_kill();
    let result = tokio::time::timeout(STDIO_SHUTDOWN_GRACE, child.wait())
        .await
        .map_err(std::io::Error::other)
        .and_then(|wait| wait.map(|_| ()));
    let _ = reap.send(result.is_ok());
    result
}

impl Drop for SafeTokioChildProcess {
    fn drop(&mut self) {
        // Group teardown is synchronous, so do it first regardless of runtime.
        let signal = if self.share_reap.is_some() {
            signal_shared_group(self.process_group.take())
        } else {
            self.kill_process_group();
            Ok(())
        };

        let Some(mut child) = self.child.take() else {
            return;
        };

        let share_reap = self.share_reap.take();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                if let Some(reap) = share_reap {
                    let _ = reap_shared(&mut child, signal, reap).await;
                } else if let Err(e) = child.kill().await {
                    tracing::warn!("Error killing MCP child process: {e}");
                }
            });
        } else if let Err(e) = std::thread::Builder::new()
            .name("mcp-stdio-child-cleanup".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::warn!("Error creating runtime to clean up MCP child process: {e}");
                        if let Err(e) = child.start_kill() {
                            tracing::warn!("Error signaling MCP child process during drop: {e}");
                        }
                        return;
                    }
                };

                rt.block_on(async move {
                    if let Some(reap) = share_reap {
                        let _ = reap_shared(&mut child, signal, reap).await;
                    } else if let Err(e) = child.kill().await {
                        tracing::warn!("Error killing MCP child process: {e}");
                    }
                });
            })
        {
            tracing::warn!("Error spawning MCP child cleanup thread: {e}");
        }
    }
}

impl Transport<RoleClient> for SafeTokioChildProcess {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.transport.send(item)
    }

    fn receive(&mut self) -> impl Future<Output = Option<RxJsonRpcMessage<RoleClient>>> + Send {
        self.transport.receive()
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.graceful_shutdown().await
    }
}

/// Whether a handshake attempt runs the `server/discover` probe phase before the legacy `initialize`.
#[derive(Clone, Copy)]
enum HandshakeProbe {
    /// Probe first; the transport is rebuilt for the legacy phase when the server is legacy.
    Discover,
    /// Legacy `initialize` only: the server is already known to be legacy (protocol-version retry).
    Skip,
}

/// Outcome of the `server/discover` probe phase (see `McpClient::probe_modern`).
enum ProbeVerdict {
    /// Modern negotiation succeeded; this running service IS the connection.
    Modern(Box<rmcp::service::RunningService<RoleClient, FuigoClientHandler>>),
    /// The server was reached but is not a usable modern server; run the
    /// legacy handshake. The probe's error is kept so a subsequent legacy
    /// failure can log both phases together.
    Legacy { probe_error: String },
}

/// Transport configuration before connection is established.
enum PendingTransport {
    Stdio(Box<SafeTokioChildProcess>),
    Http(HttpConfig),
    HttpAuth {
        config: HttpConfig,
        auth_manager: Arc<tokio::sync::Mutex<rmcp::transport::auth::AuthorizationManager>>,
    },
    /// In-process SDK MCP server reached over the ACP reverse channel (`fuigo/mcp/sdk_call`).
    /// Rebuildable from its `server_id` and invoker, so handshake failures restore like Http (unlike the consumed Stdio child).
    Acp {
        server_id: String,
        invoker: Arc<dyn crate::acp_transport::AcpReverseInvoker>,
    },
    /// F2 A2 (P-66): a stdio server whose process is not spawned yet; [`McpClient::try_handshake`] spawns it.
    /// Rebuildable, so a failed or cancelled first start restores it (unlike the consumed Stdio child).
    Deferred(Arc<StdioRecipe>),
}

/// Everything [`spawn_stdio`] needs, owned. `server` is the admitted launch object: a deferred start runs exactly what
/// passed the gate at session start and reads no config again.
struct StdioRecipe {
    server: acp::McpServerStdio,
    session_id: Option<String>,
    event_writer: fuigo_session_events::EventWriter,
    scope: Option<ProcessScope>,
    /// Deferred only: the file `server.command` named when the session admitted it, so a file that appears earlier in
    /// `PATH` before the first use is not run instead. `None` (not found then): looked up at the start, like an eager one.
    program: Option<std::path::PathBuf>,
    owner: ProcessScope,
    /// See [`DeferredStartCheck`].
    check: Option<DeferredStartCheck>,
}

/// Asked on the blocking pool before every stdio launch. `Some(why)` refuses it.
pub type DeferredStartCheck = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// How long calls to a deferred server fail at once after a start made by a call failed.
const DEFERRED_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

/// A connected MCP service (rmcp's RunningService wrapped in Arc).
/// Uses [`FuigoClientHandler`] rather than rmcp's default `ClientConfig` handler.
/// rmcp 2.1 parameterizes `RunningService` over the handler type, and `ClientConfig` is only a `ClientHandler` impl with no notification routing.
/// The custom handler keeps the same protocol behavior (same `get_info`).
/// It passes `tools/list_changed` / `resources/list_changed` notifications through to the session-actor dispatcher.
pub type McpService = Arc<RunningService<RoleClient, FuigoClientHandler>>;

/// MCP client connection state machine.
///
/// Single-flight handshake invariant: at most one task at a time may run the handshake.
/// While the handshake is in flight the state is [`ClientState::Initializing`].
/// The holder owns the transport for the duration of [`McpClient::try_handshake`].
/// Concurrent callers of [`McpClient::ensure_initialized`] observe [`ClientState::Initializing`].
/// They park on [`McpClient::init_done`] until the holder publishes a result.
enum ClientState {
    /// No transport configured. Reachable from:
    /// - [`McpClient::stub`] (test placeholder; `ensure_initialized` returns a configuration error).
    /// - Stdio handshake failure: the spawned child process is consumed by `client.serve` and cannot be reused.
    ///   Http/HttpAuth keep their `HttpConfig` clone and transition back to `Pending`.
    Empty,
    /// Transport is configured and ready for the next handshake.
    Pending(PendingTransport),
    /// A caller is currently inside [`McpClient::try_handshake`] and owns the transport.
    /// New callers MUST park on [`McpClient::init_done`] (with a bounded timeout) rather than attempt a parallel handshake.
    /// If the holder is cancelled or panics before publishing a result, an [`InitGuard`] restores the transport on a best-effort basis.
    /// Other callers can then retry.
    Initializing,
    /// Handshake completed; the service is reference-counted via `Arc`.
    Ready {
        service: McpService,
        _connected: fuigo_telemetry::activity::ActivityGaugeGuard,
    },
}

/// `Copy` projection of [`ClientState`] used for cheap state-machine inspection (see [`McpClient::state_kind`]).
/// Mirrors the variants 1:1, dropping the payloads so callers can pattern-match without borrowing the state mutex's inner data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientStateKind {
    Empty,
    Pending,
    Initializing,
    Ready,
}

/// Classification used by [`crate::liveness::spawn_transport_liveness`].
///
/// Returned by [`McpClient::liveness_check`] under a single state-mutex acquisition, so the watcher's per-tick predicate is atomic.
///
/// `Transient` covers states the watcher should silently exit on (re-handshake races, externally-reset transports, post-failure `Empty` slots).
/// Only `Ready + transport closed` produces a `TransportClosed` ACP push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessCheck {
    /// `Ready` + `is_transport_closed() == false`. Keep polling.
    Healthy,
    /// `Ready` + `is_transport_closed() == true`. Emit + exit.
    TransportClosed,
    /// Anything else (`Initializing`, `Pending`, `Empty`).
    /// The watcher exits silently: the new state is being managed externally; if it returns to `Ready` the owner can start a new watcher.
    Transient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct McpEventSource {
    pub server_id: u64,
    pub client_id: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct McpRelist {
    pub server: McpServerName,
    pub source: Option<McpEventSource>,
}

/// Events emitted by a live MCP client to its session-side dispatcher.
///
/// Produced by three sources:
///
/// 1. [`crate::liveness::spawn_transport_liveness`], when an `is_healthy` poll observes the rmcp service loop shut down (`TransportClosed`).
/// 2. [`FuigoClientHandler`] when the server pushes a notification we care about.
///    Currently `notifications/tools/list_changed` and `notifications/resources/list_changed`.
/// 3. The session/managed-config layer when a server is added, removed, or successfully (re-)initialized.
///
/// Consumers fan these out to ACP `fuigo/mcp/server_status` after 50 ms of tumbling-window coalescing keyed by `(server, kind)`.
/// See the session-actor `StatusDispatcher`.
#[derive(Debug, Clone)]
pub enum McpClientEvent {
    Owned {
        source: McpEventSource,
        event: Box<Self>,
    },
    /// The rmcp service loop has terminated; the client is no longer usable for tool calls and must be torn down (or restarted).
    TransportClosed {
        server: McpServerName,
        /// Identity of the client whose transport closed (see [`McpClient::client_id`]).
        /// A mismatch with the client currently registered under `server` marks the event stale; it must not tear down the replacement.
        /// Every emitter holds the closing `McpClient`, so the id is always known.
        client_id: u64,
    },
    /// `ensure_initialized` returned `Err(_)`.
    /// `reason` is the client-safe detail.
    HandshakeFailed {
        server: McpServerName,
        reason: String,
        /// Closed reason from the error type.
        failure: McpFailureKind,
    },
    /// Server pushed `notifications/tools/list_changed`.
    ToolsChanged { server: McpServerName },
    /// A start changed the server's status. Its list is handled by the start or the Ready event.
    ToolsAvailable {
        server: McpServerName,
        notice: Option<Box<serde_json::value::RawValue>>,
    },
    /// Server pushed `notifications/resources/list_changed`.
    ResourcesChanged { server: McpServerName },
    ElicitationComplete {
        server: McpServerName,
        elicitation_id: String,
    },
    /// Client transitioned to [`ClientState::Ready`]; dispatcher uses this to surface "ready" status without polling.
    /// Emitted from `ensure_initialized`; the dispatcher maps it to `reason=initialized`.
    /// `reason=restart_succeeded` is reserved for the restart path.
    Ready { server: McpServerName },
    /// Managed/local config diff resolved.
    /// The dispatcher fans this out into one [`Self::ConfigAdded`] / [`Self::ConfigRemoved`] event per affected server before buffering.
    ConfigDiff {
        added: Vec<McpServerName>,
        removed: Vec<McpServerName>,
        retained_cached: Vec<McpServerName>,
        removed_in_backoff: Vec<McpServerName>,
    },
    /// Per-server `(server, ConfigAdded)` fan-out variant produced by the dispatcher from a [`Self::ConfigDiff`].
    /// Keeps the invariant that the stored payload matches its `kind` key.
    /// Storing a fake `Ready` payload at a `ConfigAdded` key would be a footgun.
    /// A real `Ready` and a `ConfigDiff` can collide in the same coalesce window.
    ConfigAdded { server: McpServerName },
    /// Per-server `(server, ConfigRemoved)` fan-out variant.
    /// The dispatched analogue of [`Self::ConfigAdded`] for the removed set of a [`Self::ConfigDiff`].
    ConfigRemoved { server: McpServerName },
}

fn owned_event(source: Option<McpEventSource>, event: McpClientEvent) -> McpClientEvent {
    match source {
        Some(source) => McpClientEvent::Owned {
            source,
            event: Box::new(event),
        },
        None => event,
    }
}

/// Discriminant for [`McpClientEvent`], used as the second half of the coalescing key `(server, kind)`.
/// Two events with the same `(server, kind)` collapse into the latest one inside the dispatcher's 50 ms window.
///
/// Distinct from [`McpClientEvent`] because the latter carries payload (e.g. `reason` on `HandshakeFailed`).
/// Payload must not participate in equality / hashing.
#[derive(Debug, Clone, Copy, Hash, Eq, PartialEq)]
pub enum McpClientEventKind {
    TransportClosed,
    HandshakeFailed,
    ToolsChanged,
    ResourcesChanged,
    ElicitationComplete,
    Ready,
    ConfigAdded,
    ConfigRemoved,
}

impl McpClientEvent {
    /// Server name carried by the event, if any.
    ///
    /// Returns `None` only for [`McpClientEvent::ConfigDiff`].
    /// That variant is fanned out per-server by the dispatcher into [`Self::ConfigAdded`] / [`Self::ConfigRemoved`].
    /// Each fan-out child has a single server name.
    pub fn server_name(&self) -> Option<&str> {
        match self {
            Self::TransportClosed { server, .. }
            | Self::HandshakeFailed { server, .. }
            | Self::ToolsChanged { server }
            | Self::ToolsAvailable { server, .. }
            | Self::ResourcesChanged { server }
            | Self::ElicitationComplete { server, .. }
            | Self::Ready { server }
            | Self::ConfigAdded { server }
            | Self::ConfigRemoved { server } => Some(server.as_str()),
            Self::Owned { event, .. } => event.server_name(),
            Self::ConfigDiff { .. } => None,
        }
    }
}

type RetryCooldown = parking_lot::Mutex<Option<(tokio::time::Instant, String)>>;

/// Restore the transport if the single-flight holder is cancelled before publishing.
struct InitGuard {
    state: Arc<Mutex<ClientState>>,
    init_done: Arc<Notify>,
    cooldown: Arc<RetryCooldown>,
    restore: Option<PendingTransport>,
    armed: bool,
}

impl InitGuard {
    fn restore(
        state: &mut ClientState,
        transport: Option<PendingTransport>,
        cooldown: &RetryCooldown,
    ) {
        if matches!(state, ClientState::Initializing) {
            if let Some((failed_at, _)) = cooldown.lock().as_mut() {
                *failed_at = tokio::time::Instant::now();
            }
            *state = transport.map_or(ClientState::Empty, ClientState::Pending);
        }
    }
}

impl Drop for InitGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let transport = self.restore.take();
        if let Ok(mut state) = self.state.try_lock() {
            Self::restore(&mut state, transport, &self.cooldown);
            drop(state);
            self.init_done.notify_waiters();
        } else {
            let state = self.state.clone();
            let init_done = self.init_done.clone();
            let cooldown = self.cooldown.clone();
            tokio::spawn(async move {
                let mut state = state.lock().await;
                Self::restore(&mut state, transport, &cooldown);
                drop(state);
                init_done.notify_waiters();
            });
        }
    }
}

/// Build a restorable handle for a pending transport, or `None` if the transport cannot be reused after a handshake failure.
///
/// `PendingTransport` deliberately does not implement `Clone`.
/// The `Stdio` variant owns a [`tokio::process::Child`] that is consumed by `client.serve`, and a "restored" Stdio entry would be a dead handle.
/// HTTP and HttpAuth, by contrast, only carry config and an `Arc` to a shared auth manager, so a clone is the canonical way to retry.
fn restorable_transport(pending: &PendingTransport) -> Option<PendingTransport> {
    match pending {
        PendingTransport::Http(cfg) => Some(PendingTransport::Http(cfg.clone())),
        PendingTransport::HttpAuth {
            config,
            auth_manager,
        } => Some(PendingTransport::HttpAuth {
            config: config.clone(),
            auth_manager: auth_manager.clone(),
        }),
        PendingTransport::Acp { server_id, invoker } => Some(PendingTransport::Acp {
            server_id: server_id.clone(),
            invoker: invoker.clone(),
        }),
        PendingTransport::Deferred(recipe) => Some(PendingTransport::Deferred(recipe.clone())),
        PendingTransport::Stdio(_) => None,
    }
}

/// Which handshake phases a transport actually runs.
///
/// This is the SINGLE key for both the protocol-version fallback's gate
/// ([`restorable_http_transport`]) and every budget that has to allow for that fallback
/// ([`McpClient::version_fallback_secs`]). Keying the budget on anything else — `http_config`,
/// say — lets the two drift: a client whose budget says "no fallback" while the retry fires
/// under-sizes every waiter parked on it. Deriving both from [`transport_kind`] makes that
/// unrepresentable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransportKind {
    /// Legacy `initialize` only. [`McpClient::try_handshake`] sends stdio straight to
    /// [`McpClient::serve_legacy`]: no probe phase, and the consumed child process leaves no
    /// transport to rebuild, so no fallback either.
    Stdio,
    /// Probe + legacy. The bridge is in-process and rebuildable, but it holds no server-side
    /// session that could be pinned to a protocol version, so there is nothing to fall back for.
    Acp,
    /// Probe + legacy + the protocol-version fallback on a rebuilt transport.
    Http,
}

/// The one place that classifies a [`PendingTransport`]. See [`TransportKind`].
fn transport_kind(pending: &PendingTransport) -> TransportKind {
    match pending {
        PendingTransport::Stdio(_) | PendingTransport::Deferred(_) => TransportKind::Stdio,
        PendingTransport::Acp { .. } => TransportKind::Acp,
        PendingTransport::Http(_) | PendingTransport::HttpAuth { .. } => TransportKind::Http,
    }
}

fn is_deferred_state(state: &ClientState) -> bool {
    matches!(state, ClientState::Pending(PendingTransport::Deferred(_)))
}

/// Like [`restorable_transport`], but only for the HTTP transports whose sessions live on the
/// server: those are the ones that can bind a session to the protocol version the client REQUESTED
/// rather than the one the server negotiated. Stdio has no server-side session; the ACP bridge is
/// in-process.
fn restorable_http_transport(pending: &PendingTransport) -> Option<PendingTransport> {
    match transport_kind(pending) {
        TransportKind::Http => restorable_transport(pending),
        TransportKind::Stdio | TransportKind::Acp => None,
    }
}

/// The protocol version this client asks for on the first legacy `initialize`.
///
/// This pin currently equals rmcp 3.2 LATEST. The explicit constant must remain so a future rmcp
/// bump cannot silently move the wire. 2026-07-28 brings SEP-2322 multi round-trip requests
/// (`input_required` results); older servers negotiate down and keep the server-initiated
/// `elicitation/create` flow. Session-less 2026-07-28 servers (SEP-2575) never answer
/// `initialize` at all: they are reached through the `server/discover` probe that precedes the
/// legacy handshake on every rebuildable transport (see `McpClient::probe_modern`).
const REQUESTED_PROTOCOL_VERSION: rmcp::model::ProtocolVersion =
    rmcp::model::ProtocolVersion::V_2026_07_28;

/// The version the first handshake falls back to when an HTTP server rejects the requested one.
/// rmcp's `LATEST` and the newest version hosted servers are known to hold a session at.
const FALLBACK_PROTOCOL_VERSION: rmcp::model::ProtocolVersion =
    rmcp::model::ProtocolVersion::V_2025_11_25;

/// Monotonic source for [`McpClient::client_id`].
/// Process-global so every client instance (including test stubs) gets a unique identity.
static NEXT_CLIENT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_client_id() -> u64 {
    NEXT_CLIENT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

pub struct McpClient {
    /// Unique identity of this client *instance*. See [`Self::client_id`].
    client_id: u64,
    server_name: McpServerName,
    pooled: bool,
    state: Arc<Mutex<ClientState>>,
    /// Wakes [`Self::ensure_initialized`] callers that observed [`ClientState::Initializing`] and parked.
    /// Notified after each handshake attempt finishes (success **or** failure) and `state` has been updated.
    /// See [`ClientState`] for the single-flight invariant this preserves.
    ///
    /// The model's first tool dispatch can race the background `get_tool_registrations` handshake.
    /// Parking here (instead of failing fast) keeps that race from leaking an error into model-visible tool results.
    init_done: Arc<Notify>,
    /// Which handshake phases this client's transport runs; see [`TransportKind`].
    /// Snapshotted from the [`PendingTransport`] this client was built with, so it stays true
    /// after the transport moves into [`ClientState::Pending`].
    transport_kind: TransportKind,
    startup_timeout_sec: u64,
    /// The outer deadline a deadline-driven caller (today `drive_server_starts`) gave this
    /// server, if any. It caps [`Self::startup_timeout_sec`] at construction and bounds each
    /// handshake RETRY in [`Self::ensure_initialized`], so the whole `ensure_initialized`
    /// surfaces its own per-server error instead of being cancelled by the caller's deadline.
    /// `None` on the ordinary config path: retries are then bounded only per phase, as before.
    handshake_deadline_sec: Option<u64>,
    tool_timeout_sec: u64,
    /// Per-tool timeout overrides in seconds.
    /// Looked up by tool name; falls back to `tool_timeout_sec` when a tool isn't listed.
    tool_timeouts: HashMap<ToolName, u64>,
    /// See [`McpServerMetaConfig::expose_image_base64`].
    expose_image_base64: bool,
    /// Shared `AuthorizationManager` for OAuth-enabled servers.
    /// `AuthClient` inside the transport holds a clone of this Arc so token updates are visible to both the transport and the re-auth path.
    auth_manager: Option<Arc<tokio::sync::Mutex<rmcp::transport::auth::AuthorizationManager>>>,
    observed_token: Option<crate::credentials::ObservedAccessToken>,
    /// Stored for OAuth clients so we can rebuild the transport after re-auth.
    http_config: Option<HttpConfig>,
    /// BYO OAuth config for the full browser flow fallback (when refresh fails).
    byo_oauth_config: Option<McpOAuthConfig>,
    /// Rate limit on this server's reconnect warnings; passed to each HTTP transport so rebuilds keep the limit.
    warn_budget: crate::mcp_http_client::WarnBudget,
    /// The transport to rebuild on a dead connection; see [`McpClient::reset_transport`].
    /// `None` for transports that can't reconnect, e.g. Stdio (whose child process is consumed by the handshake and can't be restarted from here).
    reconnect: Option<PendingTransport>,
    /// Event sink for transport-closed pollers, server-pushed `tools/list_changed` / `resources/list_changed` notifications, and handshake failures.
    ///
    /// The slot is `Some` after [`Self::set_event_tx`] is called and `None` otherwise.
    /// The `Arc<Mutex<...>>` is **shared with [`FuigoClientHandler`]** constructed by [`Self::make_client_handler`].
    /// The handler holds a clone of the same Arc and reads through it on every notification.
    /// Snapshotting the slot at handshake time would mean a session that wired `notify_tx` post-handshake silently lost every notification.
    /// That loss would last for the life of the connection.
    ///
    /// `None` in three cases:
    /// 1. Test stubs and standalone-pool fixtures that don't need cross-component event flow.
    /// 2. Subagent / shared-pool snapshots: only the **parent** session owns these events.
    ///    A subagent that inherits a shared `Arc<McpClient>` reads tools through it but does not install its own dispatcher.
    ///    The parent's [`crate::liveness::TransportLivenessHandle`] already covers it.
    /// 3. Brand-new clients before the session's per-server task has called [`Self::set_event_tx`].
    ///
    /// `parking_lot::Mutex` is sufficient: the lock is never held across an `.await`, and the handler's `emit` path is short and allocation-free.
    notify_tx: SharedEventTx,
    elicitation_tx: crate::elicitation::SharedElicitationTx,
    /// Shared with the [`FuigoClientHandler`], which records `elicitation/create` requests on the running call.
    request_tracker: Arc<crate::elicitation::RequestTracker>,
    /// In-flight progress tokens of this client's tool calls; shared with its [`FuigoClientHandler`].
    progress: Arc<crate::progress::ProgressRegistry>,
    /// Source of [`crate::progress::Generation`]s: one per handler built, i.e. one per connection.
    progress_generations: std::sync::atomic::AtomicU64,
    /// RAII handle for the per-client transport-liveness poller.
    ///
    /// `Some` after [`Self::arm_liveness_watcher`] succeeds; `None` initially.
    /// The poller clears the slot itself when it exits (on `TransportClosed`, or when the state drifts out of `Ready` during a re-handshake).
    /// See [`crate::liveness::spawn_transport_liveness`].
    /// Clearing keeps subsequent `arm_liveness_watcher` calls from being silently blocked by a dead-but-still-present handle.
    ///
    /// `parking_lot::Mutex` is sufficient because the lock is only ever held for the duration of a slot swap.
    /// The poller task uses an internal `Arc` clone of this mutex (the same memory) so it can clear the slot before `break`.
    liveness_handle: Arc<parking_lot::Mutex<Option<crate::liveness::TransportLivenessHandle>>>,
    /// What the `headers_helper` gave on the last connect that ran it, until read by
    /// [`Self::take_headers_helper_outcome`].
    headers_helper_outcome:
        parking_lot::Mutex<Option<Result<(), crate::headers_helper::HeadersHelperError>>>,
    /// F2 A1: the instructions from this server's tool-cache entry, returned by [`Self::server_instructions`]
    /// while the client is not Ready, so the prompt preamble is the same cold and warm.
    cached_instructions: parking_lot::Mutex<Option<String>>,
    /// F2 A1: the admission-stamp digest of the definition this client was launched from, set once by the
    /// shell. A tool-cache write seals this client's list only under this digest, never the server's current one.
    launch_digest: std::sync::OnceLock<String>,
    /// F2 A2: the sealed tool list of a client built by [`Self::new_deferred`]; `None` for every other client.
    deferred_tools: Option<Vec<rmcp::model::Tool>>,
    /// F2 A2: when the last failed start of a deferred server happened, and why; see [`DEFERRED_RETRY_COOLDOWN`].
    deferred_failure: Arc<RetryCooldown>,
    /// F2 A2: this client replaced a crashed server; see [`Self::died_soon_after_revival`].
    parked: std::sync::atomic::AtomicBool,
    /// F2 A2: when a deferred server's first start succeeded.
    ready_since: parking_lot::Mutex<Option<tokio::time::Instant>>,
    closed_at: parking_lot::Mutex<Option<tokio::time::Instant>>,
    /// F2 A2: the session dropped this server (config change, toggle-off), so a holder of this `Arc` (a subagent, a
    /// call already dispatched) must not start it.
    stdio_scope: ProcessScope,
    lifetime: CancellationToken,
    server_id: Option<u64>,
}

/// Shared sender slot: the same Arc lives on the [`McpClient`] and the [`FuigoClientHandler`] it constructs during [`McpClient::try_handshake`].
/// Mutating the slot via [`McpClient::set_event_tx`] is observed by the live rmcp service loop on the next notification.
/// So there's no "snapshot at handshake" hazard.
pub type SharedEventTx =
    Arc<parking_lot::Mutex<Option<tokio::sync::mpsc::UnboundedSender<McpClientEvent>>>>;

/// External-config overrides for an MCP server.
/// Surfaced to fuigo-mcp from whatever loader the host crate uses (e.g. the host's `config.toml` parser).
///
/// [`McpClient::load_timeouts`] and [`McpClient::load_expose_image_base64`] still apply the `_meta > overrides > default` precedence on top.
/// Owning these types here keeps MCP transport state free of the host's TOML schema.
///
/// Name retained for call-site stability; struct now carries non-timeout config too (e.g. [`Self::expose_image_base64`]).
#[derive(Default, Debug, Clone)]
pub struct McpClientTimeoutOverrides {
    /// Server startup timeout in seconds.
    pub startup_timeout_sec: Option<u64>,
    /// Outer deadline, in seconds, that the caller will cancel the whole handshake at.
    ///
    /// Deadline-driven callers set THIS rather than computing a startup budget themselves: only
    /// the client knows which handshake phases its transport runs, and a transport-blind budget
    /// either starves a phase or reserves time for one that never runs.
    /// It caps the resolved [`Self::startup_timeout_sec`] and bounds each handshake retry.
    pub handshake_deadline_sec: Option<u64>,
    /// Default per-tool timeout in seconds (used when a tool has no entry in `tool_timeouts`).
    pub tool_timeout_sec: Option<u64>,
    /// Per-tool timeout overrides in seconds, keyed by tool name.
    pub tool_timeouts: Option<HashMap<String, u64>>,
    /// See [`McpServerMetaConfig::expose_image_base64`].
    pub expose_image_base64: Option<bool>,
}

impl McpClient {
    fn load_timeouts(
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> (u64, u64, HashMap<ToolName, u64>) {
        // _meta > overrides > default
        // env / config / requirements / remote are resolved by the shell and injected via `overrides.startup_timeout_sec`
        let startup = meta_config
            .and_then(|mc| mc.startup_timeout_ms)
            .map(|ms| ms.div_ceil(1000))
            .or_else(|| overrides.and_then(|o| o.startup_timeout_sec))
            .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SECS);

        let tool = meta_config
            .and_then(|mc| mc.tool_timeout_ms)
            .map(|ms| ms.div_ceil(1000))
            .or_else(|| overrides.and_then(|o| o.tool_timeout_sec))
            .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS);

        // Per-tool overrides: external base, _meta overrides on top.
        // Precedence: _meta per-tool > overrides per-tool > (falls back to server-level `tool`)
        let mut tool_timeouts = HashMap::new();

        // Layer 1: overrides (already in seconds)
        if let Some(o) = overrides
            && let Some(ref tt) = o.tool_timeouts
        {
            tool_timeouts.extend(tt.iter().map(|(k, v)| (k.clone(), *v)));
        }

        // Layer 2: _meta tool_timeouts_ms (milliseconds to seconds), overrides external config
        if let Some(mc) = meta_config
            && let Some(ref tt) = mc.tool_timeouts_ms
        {
            for (k, v) in tt {
                tool_timeouts.insert(k.clone(), v.div_ceil(1000));
            }
        }

        (startup, tool, tool_timeouts)
    }

    /// `_meta > overrides > default(false)`, mirroring [`Self::load_timeouts`].
    fn load_expose_image_base64(
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> bool {
        meta_config
            .and_then(|mc| mc.expose_image_base64)
            .or_else(|| overrides.and_then(|o| o.expose_image_base64))
            .unwrap_or(false)
    }

    /// The ONLY place that writes the `McpClient { .. }` struct literal.
    /// Every constructor funnels through here so adding a field touches one site.
    /// `reconnect` is snapshotted from the transport before it is moved into [`ClientState::Pending`].
    /// It is `None` for non-reconnectable transports like Stdio; see [`restorable_transport`].
    #[allow(clippy::too_many_arguments)]
    fn new_with_transport(
        server_name: String,
        transport: PendingTransport,
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
        auth_manager: Option<Arc<tokio::sync::Mutex<rmcp::transport::auth::AuthorizationManager>>>,
        observed_token: Option<crate::credentials::ObservedAccessToken>,
        http_config: Option<HttpConfig>,
        byo_oauth_config: Option<McpOAuthConfig>,
    ) -> Self {
        let reconnect = restorable_transport(&transport);
        let kind = transport_kind(&transport);
        // Config removal must stop this process even when a subagent still holds the client.
        let stdio_scope = match &transport {
            PendingTransport::Stdio(child) => child.owner.clone(),
            PendingTransport::Deferred(recipe) => recipe.owner.clone(),
            _ => ProcessScope::new(),
        };
        let (mut startup_timeout_sec, tool_timeout_sec, tool_timeouts) =
            Self::load_timeouts(overrides, meta_config);
        // A caller-supplied deadline caps the resolved budget, per transport. It never RAISES it:
        // `_meta`/config values still win below the cap, which is why the bind path stopped
        // computing the budget itself (its `overrides.startup_timeout_sec` beat everything).
        let handshake_deadline_sec = overrides.and_then(|o| o.handshake_deadline_sec);
        if let Some(deadline_secs) = handshake_deadline_sec {
            startup_timeout_sec =
                startup_timeout_sec.min(Self::startup_within_deadline(deadline_secs, kind));
        }
        let expose_image_base64 = Self::load_expose_image_base64(overrides, meta_config);
        Self {
            client_id: next_client_id(),
            server_name,
            pooled: false,
            state: Arc::new(Mutex::new(ClientState::Pending(transport))),
            init_done: Arc::new(Notify::new()),
            transport_kind: kind,
            handshake_deadline_sec,
            startup_timeout_sec,
            tool_timeout_sec,
            tool_timeouts,
            expose_image_base64,
            auth_manager,
            observed_token,
            http_config,
            byo_oauth_config,
            warn_budget: crate::mcp_http_client::WarnBudget::default(),
            reconnect,
            notify_tx: Arc::new(parking_lot::Mutex::new(None)),
            elicitation_tx: Arc::new(parking_lot::Mutex::new(None)),
            request_tracker: Arc::default(),
            progress: Arc::default(),
            progress_generations: std::sync::atomic::AtomicU64::new(0),
            liveness_handle: Arc::new(parking_lot::Mutex::new(None)),
            headers_helper_outcome: parking_lot::Mutex::new(None),
            cached_instructions: parking_lot::Mutex::new(None),
            launch_digest: std::sync::OnceLock::new(),
            deferred_tools: None,
            deferred_failure: Arc::default(),
            parked: std::sync::atomic::AtomicBool::new(false),
            ready_since: parking_lot::Mutex::new(None),
            closed_at: parking_lot::Mutex::new(None),
            stdio_scope,
            lifetime: CancellationToken::new(),
            server_id: None,
        }
    }

    fn new_http_auth(
        server_name: String,
        config: HttpConfig,
        auth_manager: Arc<tokio::sync::Mutex<rmcp::transport::auth::AuthorizationManager>>,
        observed_token: crate::credentials::ObservedAccessToken,
        byo_oauth_config: Option<McpOAuthConfig>,
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> Self {
        Self::new_with_transport(
            server_name,
            PendingTransport::HttpAuth {
                config: config.clone(),
                auth_manager: auth_manager.clone(),
            },
            overrides,
            meta_config,
            Some(auth_manager),
            Some(observed_token),
            Some(config),
            byo_oauth_config,
        )
    }

    pub fn has_auth(&self) -> bool {
        self.auth_manager.is_some()
    }

    /// Whether a failed first handshake of this client should be reported as "sign in again" (`needs_auth`).
    ///
    /// Any failure of an OAuth client is, except [`McpError::Unreachable`]: the handshake returns that only when a saved
    /// login exists and merely waits for authorization-server metadata that could not be fetched (P151, B33), which
    /// is a connection problem to retry with the login kept.
    pub fn init_failure_needs_auth(&self, error: &McpError) -> bool {
        self.oauth_failure_needs_auth(error)
            || (!error.is_unreachable()
                && self.is_http()
                && !self.has_configured_auth_header()
                && error.is_auth_rejection())
    }

    /// The typed half of [`Self::init_failure_needs_auth`]: the client is configured for OAuth and the failure is not a
    /// plain connectivity verdict.
    fn oauth_failure_needs_auth(&self, error: &McpError) -> bool {
        !error.is_unreachable() && self.has_auth()
    }

    /// The closed reason to report for a failed start. The ONE function behind both the shell push and the dispatcher push.
    /// `NeedsAuth` (silent in a headless run) only on typed evidence: the spawn-time `AuthRequired`, a typed HTTP 401/403,
    /// or an OAuth-configured client (the condition of [`Self::init_failure_needs_auth`], minus its word match). A stdio
    /// or in-process server is never `NeedsAuth`. An HTTP error that merely reads like auth is `ServerRejected`.
    pub fn start_failure_kind(&self, error: &McpError) -> McpFailureKind {
        classify_start_failure(error, self.is_http(), self.oauth_failure_needs_auth(error))
    }

    /// Try to recover tokens from disk or via refresh; no browser flow.
    ///
    /// Returns true if valid tokens were found (from another session/process writing to the credential store, or a successful token refresh).
    /// Used by `retry_auth_required_servers` on overlay refresh.
    pub async fn try_reauth_from_disk(&self) -> bool {
        let (Some(auth_mgr), Some(config)) = (&self.auth_manager, &self.http_config) else {
            return false;
        };

        {
            let mut mgr = auth_mgr.lock().await;
            let token_before = self.observed_token.as_ref().and_then(|o| o.snapshot());
            let ready = crate::oauth::ensure_oauth_ready(&self.server_name, &mut mgr)
                .await
                .hydrated;
            let token_after = self.observed_token.as_ref().and_then(|o| o.snapshot());
            if token_after.is_some() && token_after != token_before {
                tracing::info!(
                    server = self.server_name.as_str(),
                    "Loaded fresh tokens from disk"
                );
                drop(mgr);
                self.replace_state(ClientState::Pending(PendingTransport::HttpAuth {
                    config: config.clone(),
                    auth_manager: auth_mgr.clone(),
                }))
                .await;
                return true;
            }
            if !ready {
                return false;
            }
        }

        let refresh_ok = {
            let mgr = auth_mgr.lock().await;
            crate::http_policy::refresh_logged(&mgr, &self.server_name).await
        };

        if refresh_ok {
            self.replace_state(ClientState::Pending(PendingTransport::HttpAuth {
                config: config.clone(),
                auth_manager: auth_mgr.clone(),
            }))
            .await;
            return true;
        }

        false
    }

    /// Force token acquisition and reset the transport so the next `ensure_initialized` rebuilds it with the fresh token.
    ///
    /// Tries in order:
    /// 1. Reload from disk (picks up tokens from background auth task)
    /// 2. Refresh via refresh_token grant
    /// 3. Full browser-based OAuth flow, unless the refresh failure was a pure network failure ([`mcp_refresh_failure_is_transient`]).
    ///    The stored refresh token is then still presumed valid.
    ///    Opening a browser tab / re-running DCR for a Wi-Fi blip right after wake-from-sleep is both useless and destructive.
    ///    Useless because the IdP is unreachable for the browser too; destructive because it discards a working credential.
    pub async fn force_reauth(&self, force: bool) -> bool {
        self.force_reauth_with_reason(force).await.is_ok()
    }

    /// [`Self::force_reauth`] that says why it failed, for a client that asked to sign in (P151). The reason names
    /// the refused step and addresses, never a credential.
    pub async fn force_reauth_with_reason(&self, force: bool) -> Result<(), String> {
        let (Some(auth_mgr), Some(config)) = (&self.auth_manager, &self.http_config) else {
            return Err("the server has no OAuth sign-in".to_string());
        };

        let ready = {
            let mut mgr = auth_mgr.lock().await;
            let token_before = self.observed_token.as_ref().and_then(|o| o.snapshot());
            let ready = crate::oauth::ensure_oauth_ready(&self.server_name, &mut mgr)
                .await
                .hydrated;
            let token_after = self.observed_token.as_ref().and_then(|o| o.snapshot());
            if token_after.is_some() && token_after != token_before {
                tracing::info!(
                    server = self.server_name.as_str(),
                    "Loaded fresh tokens from disk (background auth or other process)"
                );
                drop(mgr);
                self.replace_state(ClientState::Pending(PendingTransport::HttpAuth {
                    config: config.clone(),
                    auth_manager: auth_mgr.clone(),
                }))
                .await;
                return Ok(());
            }
            ready
        };

        if ready {
            let (refresh_result, refusal) = {
                let mgr = auth_mgr.lock().await;
                crate::http_policy::capture_refusal(mgr.refresh_token()).await
            };

            match refresh_result {
                Ok(_) => {
                    tracing::info!(
                        server = self.server_name.as_str(),
                        "Token refreshed successfully (no browser)"
                    );
                    self.replace_state(ClientState::Pending(PendingTransport::HttpAuth {
                        config: config.clone(),
                        auth_manager: auth_mgr.clone(),
                    }))
                    .await;
                    return Ok(());
                }
                // A refused token endpoint is permanent until the metadata changes: not a network blip.
                Err(ref e)
                    if !force
                        && mcp_refresh_failure_is_transient_unless_refused(
                            e,
                            refusal.as_deref(),
                        ) =>
                {
                    tracing::warn!(
                        server = self.server_name.as_str(),
                        "Token refresh failed transiently (network); skipping browser escalation"
                    );
                    return Err(
                        "the token refresh could not reach the authorization server; try again later"
                            .to_string(),
                    );
                }
                Err(_) => {
                    tracing::info!(
                        server = self.server_name.as_str(),
                        error = crate::http_policy::explain_token_error(refusal.as_deref()),
                        "Token refresh failed terminally; falling back to browser auth"
                    );
                }
            }
        } else if !force {
            tracing::warn!(
                server = self.server_name.as_str(),
                "OAuth client not ready (hydration failed); retrying later instead of browser auth"
            );
            return Err(
                "the saved sign-in could not be loaded (the authorization server metadata did not validate); try again later"
                    .to_string(),
            );
        }

        // Full browser-based OAuth flow.
        {
            tracing::info!(
                server = self.server_name.as_str(),
                "Falling back to browser auth"
            );
            let (result, trusted) = crate::http_policy::capture_trusted_refusal(
                crate::oauth::authenticate_mcp_server_dedup(
                    &self.server_name,
                    &config.url,
                    auth_mgr,
                    self.byo_oauth_config.as_ref(),
                    force,
                ),
            )
            .await;
            if let Err(e) = result {
                let reason = client_safe_reason(&e, trusted.as_deref());
                tracing::warn!(
                    server = self.server_name.as_str(),
                    %reason,
                    "Full re-authentication failed"
                );
                return Err(reason);
            }
        }

        self.replace_state(ClientState::Pending(PendingTransport::HttpAuth {
            config: config.clone(),
            auth_manager: auth_mgr.clone(),
        }))
        .await;
        Ok(())
    }

    /// Reset the transport so the next `ensure_initialized` rebuilds it with a fresh connection.
    ///
    /// Called when a tool call fails with a transport error (`TransportClosed`, `TransportSend`).
    /// The underlying connection is dead but the server's addressing (URL/headers for HTTP, `server_id`/invoker for ACP) is still valid.
    ///
    /// Returns `true` if the transport was reset: HTTP/HttpAuth/ACP rebuild from the `reconnect` snapshot taken at construction.
    /// Returns `false` for clients whose `reconnect` is `None` (e.g. Stdio; dead child processes can't be restarted from here).
    async fn reset_transport(&self, expected: Option<&McpService>) -> bool {
        let mut state = self.state.lock().await;
        match &*state {
            ClientState::Initializing => return false,
            ClientState::Ready { service, .. }
                if expected.is_none_or(|expected| !Arc::ptr_eq(expected, service)) =>
            {
                return false;
            }
            _ => {}
        }
        self.reset_transport_locked(&mut state)
    }

    fn reset_transport_locked(&self, state: &mut ClientState) -> bool {
        let Some(transport) = self.reconnect.as_ref().and_then(restorable_transport) else {
            return false;
        };
        if matches!(&*state, ClientState::Ready { service, .. } if service.is_transport_closed()) {
            self.note_transport_closed();
            if self.healthy_run_at_close() {
                self.parked
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            } else if self.died_soon_after_revival() {
                self.deferred_failure.lock().get_or_insert_with(|| {
                    (
                        tokio::time::Instant::now(),
                        "it stopped right after its last start".to_owned(),
                    )
                });
            }
        }
        self.set_liveness_handle(None);
        *state = ClientState::Pending(transport);
        true
    }

    /// `true` if this client has an HTTP/SSE transport.
    /// The explicit predicate for recovery gates (the proactive path only recovers HTTP clients).
    pub fn is_http(&self) -> bool {
        self.http_config.is_some()
    }

    /// `true` when this HTTP client's headers come from a `headers_helper`: a rebuild runs it again, so a rebuild
    /// (not OAuth) is how it signs in again (L-229).
    /// What the `headers_helper` gave on the last connect that ran it since the previous call (`None`: it has not run
    /// since). `/mcps` sign-in words its result by this.
    pub fn take_headers_helper_outcome(
        &self,
    ) -> Option<Result<(), crate::headers_helper::HeadersHelperError>> {
        self.headers_helper_outcome.lock().take()
    }

    pub fn has_headers_helper(&self) -> bool {
        self.http_config
            .as_ref()
            .is_some_and(|config| config.headers_helper.is_some())
    }

    /// `true` when the transport carries a config-provided `Authorization` header.
    /// Its 401s are a config problem OAuth login cannot fix (spawn and the login rebuild both skip discovery for such servers).
    pub fn has_configured_auth_header(&self) -> bool {
        self.http_config
            .as_ref()
            .is_some_and(HttpConfig::has_authorization_header)
    }

    /// `true` for an in-process SDK client reached over the ACP reverse channel (rather than HTTP/stdio).
    /// Gates liveness watching; see [`Self::arm_liveness_watcher`].
    pub fn is_acp(&self) -> bool {
        matches!(self.reconnect, Some(PendingTransport::Acp { .. }))
    }

    pub async fn service_for_call(&self) -> Result<McpService, McpError> {
        self.ensure_initialized().await
    }

    /// Rebuild the transport observed by an explicit sign-in and re-arm its watcher.
    pub async fn recover(self: &Arc<Self>) -> Result<McpService, McpError> {
        let expected = match &*self.state.lock().await {
            ClientState::Ready { service, .. } => Some(service.clone()),
            _ => None,
        };
        self.recover_transport(expected.as_ref()).await
    }

    async fn recover_transport(
        self: &Arc<Self>,
        expected: Option<&McpService>,
    ) -> Result<McpService, McpError> {
        if let Some(expected) = expected {
            self.reset_transport(Some(expected)).await;
        }
        let service = self.ensure_initialized().await?;
        let _ = self
            .arm_liveness_watcher(crate::liveness::DEFAULT_POLL_INTERVAL)
            .await;
        Ok(service)
    }

    /// Re-authentication installs new credentials after the handshake holder settles.
    async fn replace_state(&self, new_state: ClientState) {
        loop {
            let done = self.init_done.notified();
            let mut state = self.state.lock().await;
            if !matches!(&*state, ClientState::Initializing) {
                self.set_liveness_handle(None);
                *state = new_state;
                return;
            }
            drop(state);
            done.await;
        }
    }

    pub fn new_stdio(
        server_name: String,
        transport: SafeTokioChildProcess,
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> Self {
        Self::new_with_transport(
            server_name,
            PendingTransport::Stdio(Box::new(transport)),
            overrides,
            meta_config,
            None,
            None,
            None,
            None,
        )
    }

    pub fn is_pooled(&self) -> bool {
        self.pooled
    }

    pub(crate) async fn close_pooled(&self) {
        self.set_liveness_handle(None);
        self.set_event_tx(None);
        let state = std::mem::replace(&mut *self.state.lock().await, ClientState::Empty);
        if let ClientState::Ready { service, .. } = state {
            service.cancellation_token().cancel();
        }
        self.init_done.notify_waiters();
    }

    /// F2 A2: a stdio client that spawns its process on the first [`Self::ensure_initialized`] and answers tool
    /// listings from `tools` (its sealed cache entry) until then.
    fn new_deferred(
        recipe: StdioRecipe,
        tools: Vec<rmcp::model::Tool>,
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> Self {
        let mut client = Self::new_with_transport(
            recipe.server.name.clone(),
            PendingTransport::Deferred(Arc::new(recipe)),
            overrides,
            meta_config,
            None,
            None,
            None,
            None,
        );
        // Once started it is an ordinary stdio client: a crash belongs to the auto-restart ladder alone. An in-call
        // `recover` would race the dispatcher's eviction of this client and send the tool call twice.
        client.reconnect = None;
        client.deferred_tools = Some(tools);
        client
    }

    /// F2 A2: `true` for a client built to start on first use, started or not.
    pub fn starts_on_first_use(&self) -> bool {
        self.deferred_tools.is_some()
    }

    /// F2 A2: `true` while this client's process has not been started (or its last start failed).
    pub async fn is_deferred(&self) -> bool {
        is_deferred_state(&*self.state.lock().await)
    }

    /// F2 A2: the session no longer has this server; see `stdio_scope`.
    fn retire(&self) {
        if !self.is_retired() {
            self.lifetime.cancel();
            retire_scope(&self.stdio_scope);
        }
    }

    pub fn is_retired(&self) -> bool {
        self.lifetime.is_cancelled() || self.stdio_scope.is_closed()
    }

    pub fn invalidate_client(&self) {
        self.lifetime.cancel();
    }

    pub async fn retired(&self) {
        self.lifetime.cancelled().await;
    }

    /// F2 A2: this client stands in for a server whose restarts are exhausted. With `cooling`, that server was
    /// itself a revived one that stopped right away: calls fail at once for the cool-down, as after a failed start.
    pub fn mark_parked(&self, cooling: bool) {
        self.parked.store(true, std::sync::atomic::Ordering::SeqCst);
        if cooling {
            *self.deferred_failure.lock() = Some((
                tokio::time::Instant::now(),
                "it stopped right after its last start".to_string(),
            ));
        }
    }

    /// F2 A2: a parked server that a call started again and that was up for less than the cool-down. Asked when
    /// it died: the restart ladder already failed for it once and would spawn it three more times per call.
    pub fn died_soon_after_revival(&self) -> bool {
        self.parked.load(std::sync::atomic::Ordering::SeqCst)
            && self
                .run_at_close()
                .is_some_and(|run| run < DEFERRED_RETRY_COOLDOWN)
    }

    pub(crate) fn note_transport_closed(&self) {
        self.closed_at
            .lock()
            .get_or_insert_with(tokio::time::Instant::now);
    }

    fn run_at_close(&self) -> Option<std::time::Duration> {
        let closed = (*self.closed_at.lock()).unwrap_or_else(tokio::time::Instant::now);
        (*self.ready_since.lock()).map(|ready| closed.saturating_duration_since(ready))
    }

    pub(crate) fn healthy_run_at_close(&self) -> bool {
        self.run_at_close()
            .is_some_and(|run| run >= DEFERRED_RETRY_COOLDOWN)
    }

    pub async fn mark_http_recovery_exhausted(&self) {
        let state = self.state.lock().await;
        if self.is_retired()
            || !self.is_http()
            || matches!(&*state, ClientState::Initializing | ClientState::Empty)
            || matches!(&*state, ClientState::Ready { service, .. } if !service.is_transport_closed())
        {
            return;
        }
        self.parked.store(true, std::sync::atomic::Ordering::SeqCst);
        self.deferred_failure.lock().get_or_insert_with(|| {
            (
                tokio::time::Instant::now(),
                "connection retries were exhausted".to_owned(),
            )
        });
    }

    pub async fn renew_transport_retry(&self) -> bool {
        let mut state = self.state.lock().await;
        if self.is_retired() {
            return false;
        }
        if self.is_http()
            && matches!(&*state, ClientState::Ready { service, .. } if service.is_transport_closed())
            && (self.died_soon_after_revival() || self.deferred_failure.lock().is_some())
        {
            self.reset_transport_locked(&mut state);
        }
        if !matches!(&*state, ClientState::Pending(_)) {
            return false;
        }
        let mut failure = self.deferred_failure.lock();
        if let Some((failed_at, _)) = failure.as_mut() {
            *failed_at = tokio::time::Instant::now() - DEFERRED_RETRY_COOLDOWN;
            true
        } else {
            false
        }
    }

    /// Never read the trust store or disabled list on the reactor.
    async fn deferred_start_revoked(&self, recipe: &StdioRecipe) -> Option<McpError> {
        let name = self.server_name.clone();
        let check = recipe.check.clone();
        let why = if self.is_retired() {
            "it was removed or disabled".to_string()
        } else {
            let check = check?;
            tokio::task::spawn_blocking(move || check(&name))
                .await
                .unwrap_or_else(|_| Some("start check failed".to_string()))?
        };
        Some(McpError::SpawnFailed {
            server: self.server_name.clone(),
            source: std::io::Error::other(StartRefused(self.server_name.clone(), why)),
        })
    }

    /// F2 A2: why a deferred server may not be started yet: its last start failed a moment ago.
    fn deferred_start_cooling(&self) -> Option<McpError> {
        let failure = self.deferred_failure.lock();
        let (failed_at, reason) = failure.as_ref()?;
        let since = failed_at.elapsed();
        if since >= DEFERRED_RETRY_COOLDOWN {
            return None;
        }
        // The deadline is monotonic. Convert to wall time only for the message.
        let failed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .saturating_sub(since);
        let clock = |secs: u64| {
            format!(
                "{:02}:{:02}:{:02}",
                secs / 3600 % 24,
                secs / 60 % 60,
                secs % 60
            )
        };
        Some(McpError::ClientError(format!(
            "MCP server `{}` is unavailable (start failed at {} UTC: {reason}); it will be retried on a call made after {} UTC",
            self.server_name,
            clock(failed.as_secs()),
            clock((failed + DEFERRED_RETRY_COOLDOWN).as_secs()),
        )))
    }

    /// Build a client for an in-process SDK MCP server reached over the ACP reverse channel.
    /// `server_id` is the id the agent echoes back in `fuigo/mcp/sdk_call`; the `invoker` performs the reverse request.
    /// Same downstream path as HTTP/stdio.
    pub fn new_acp(
        server_name: String,
        server_id: String,
        invoker: Arc<dyn crate::acp_transport::AcpReverseInvoker>,
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> Self {
        Self::new_with_transport(
            server_name,
            PendingTransport::Acp { server_id, invoker },
            overrides,
            meta_config,
            None,
            None,
            None,
            None,
        )
    }

    pub fn new_http(
        server_name: String,
        config: HttpConfig,
        overrides: Option<&McpClientTimeoutOverrides>,
        meta_config: Option<&McpServerMetaConfig>,
    ) -> Self {
        Self::new_with_transport(
            server_name,
            PendingTransport::Http(config.clone()),
            overrides,
            meta_config,
            None,
            None,
            Some(config),
            None,
        )
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Unique identity of this client *instance*.
    /// Two clients for the same server name (e.g. a dead client and its replacement after a config remove+re-add) have different ids.
    /// Carried on [`McpClientEvent::TransportClosed`] so consumers can tell a death event for the current client from a stale predecessor's.
    pub fn client_id(&self) -> u64 {
        self.client_id
    }

    /// Record the admission-stamp digest this client was launched with (first call wins).
    pub fn set_launch_digest(&self, digest: String) {
        let _ = self.launch_digest.set(digest);
    }

    /// The admission-stamp digest this client was launched with, if its definition had a stamp.
    pub fn launch_digest(&self) -> Option<&str> {
        self.launch_digest.get().map(String::as_str)
    }

    pub fn startup_timeout_sec(&self) -> u64 {
        self.startup_timeout_sec
    }

    pub fn tool_timeout_sec(&self) -> u64 {
        self.tool_timeout_sec
    }

    /// See [`McpServerMetaConfig::expose_image_base64`].
    pub fn expose_image_base64(&self) -> bool {
        self.expose_image_base64
    }

    /// Resolve the timeout for a specific tool.
    ///
    /// Precedence (highest to lowest):
    /// 1. `_meta.mcpConfig.<server>.toolTimeoutsMs.<tool>`
    /// 2. `config.toml [mcp_servers.<server>].tool_timeouts.<tool>`
    /// 3. `_meta.mcpConfig.<server>.toolTimeoutMs`
    /// 4. `config.toml [mcp_servers.<server>].tool_timeout_sec`
    /// 5. Default (60s)
    ///
    /// Steps 1 and 2 are already merged into `self.tool_timeouts` at construction.
    /// Steps 3 through 5 are already resolved into `self.tool_timeout_sec`.
    pub fn tool_timeout_for(&self, tool_name: &str) -> u64 {
        self.tool_timeouts
            .get(tool_name)
            .copied()
            .unwrap_or(self.tool_timeout_sec)
    }

    /// Drive the MCP handshake to completion, or return the cached service if one is already established.
    /// Single-flight semantics are safe under arbitrary concurrent callers.
    ///
    /// ## Concurrency contract
    ///
    /// At most one task at a time runs [`Self::try_handshake`]; that task holds the transport and observes [`ClientState::Initializing`].
    /// Other concurrent callers park on [`Self::init_done`] (with a bounded timeout) instead of issuing parallel handshakes or failing immediately.
    /// When the holder publishes a result, all parked waiters re-check `state` and either:
    ///
    /// - return the freshly-stored [`McpService`] (handshake succeeded),
    /// - take ownership of the freshly-restored transport and run their own handshake (handshake failed but transport is restorable),
    /// - or surface the error (a failed Stdio handshake leaves no restorable transport, so [`ClientState::Empty`]).
    ///
    /// ## Cancellation safety
    ///
    /// [`InitGuard`]'s `Drop` restores the transport before waking parked callers, using a task when the state lock is held.
    pub async fn ensure_initialized(&self) -> Result<McpService, McpError> {
        tokio::select! {
            biased;
            _ = self.retired() => Err(McpError::ClientError(format!(
                "MCP server '{}' was removed or disabled",
                self.server_name,
            ))),
            // Boxed: a handshake is large and every tool call carries one.
            result = Box::pin(self.ensure_live_transport()) => result,
        }
    }

    async fn ensure_live_transport(&self) -> Result<McpService, McpError> {
        // Bound how long a parked caller waits on `init_done` before surfacing an error
        // The holder's whole `ensure_initialized` — not one `try_handshake` — is what a waiter has
        // to sit through: the probe phase, the legacy phase, the protocol-version fallback, and for
        // an OAuth client a token refresh and a second handshake (see `handshake_worst_case_secs`)
        // Anything beyond that plus a 1 s margin means the holder was dropped without restoring the transport (cancellation under heavy contention)
        // Wedging silently would recreate the exact "stuck client" failure mode
        let inflight_wait =
            std::time::Duration::from_secs(self.handshake_worst_case_secs().saturating_add(1));

        // Drive the loop body until we either return directly or break out with an owned `PendingTransport`
        // We deliberately use a labelled `loop` with a `break <expr>`
        // The compiler then proves every arm of the inner match either diverges (return / continue) or yields the transport
        // No `unreachable!()` escape hatch needed
        let pending: PendingTransport = loop {
            // Subscribe to `init_done` BEFORE inspecting `state` so a wake-up fired between our state check and the wait can't be lost
            // `tokio::sync::Notify` only delivers a permit to notify-futures that exist at the time of `notify_waiters`
            let notified = self.init_done.notified();
            tokio::pin!(notified);

            let mut guard = self.state.lock().await;
            if self.is_retired() {
                return Err(McpError::ClientError(format!(
                    "MCP server `{}` was removed or disabled; it was not started",
                    self.server_name
                )));
            }
            if self.is_http()
                && matches!(&*guard, ClientState::Ready { service, .. } if service.is_transport_closed())
            {
                self.reset_transport_locked(&mut guard);
            }
            // Swap the current state for `Initializing` up front and match on the OWNED previous value
            // This avoids the match-by-ref, `mem::replace`, re-match, `unreachable!()` dance
            // The compiler can bind `ClientState::Pending(t)` directly from an owned value with no irrefutable-let hole
            // Non-Pending arms restore their original variant before falling through
            // The lock is held the entire window so the brief `Initializing` placeholder is invisible to other callers
            // Cost is one trivial unit-variant write per non-Pending call (plus an `Arc::clone` on the Ready path); negligible
            match std::mem::replace(&mut *guard, ClientState::Initializing) {
                ClientState::Ready {
                    service,
                    _connected,
                } => {
                    let ready = service.clone();
                    *guard = ClientState::Ready {
                        service,
                        _connected,
                    };
                    return Ok(ready);
                }
                ClientState::Empty => {
                    *guard = ClientState::Empty;
                    return Err(McpError::ClientError(format!(
                        "MCP client {} has no transport configured",
                        self.server_name,
                    )));
                }
                ClientState::Initializing => {
                    // Another caller already owns the slot
                    // Restore the placeholder we just swapped in (semantically a no-op since `Initializing` is a unit variant)
                    // Drop the lock and park on `init_done`
                    *guard = ClientState::Initializing;
                    drop(guard);
                    match tokio::time::timeout(inflight_wait, notified.as_mut()).await {
                        Ok(()) => continue,
                        Err(_) => {
                            return Err(McpError::ClientError(format!(
                                "MCP client {} init still in progress after {}s",
                                self.server_name,
                                inflight_wait.as_secs(),
                            )));
                        }
                    }
                }
                ClientState::Pending(transport) => {
                    if let Some(refusal) = self.deferred_start_cooling() {
                        *guard = ClientState::Pending(transport);
                        return Err(refusal);
                    }
                    break transport;
                }
            }
        };

        // Lock released. Run the handshake outside the lock so other callers can park on `init_done` instead of stalling on `state.lock()`.

        // Clone the transport's restorable handle twice: once for the failure-path retry below, once for the drop guard
        // `PendingTransport` is intentionally not `Clone` (Stdio's `TokioChildProcess` is unique)
        // The helper returns `None` for Stdio (whose handshake failures cannot be recovered without a fresh spawn)
        let restore = restorable_transport(&pending);
        let restore_for_guard = restorable_transport(&pending);

        // Drop guard: restore `Pending(restore)` if `try_handshake` panics or is cancelled before we publish a result
        // Other callers then don't stall on `Initializing` forever
        // Disarm under the publication lock so cancellation while waiting for it still restores the transport.
        let mut init_guard = InitGuard {
            state: self.state.clone(),
            init_done: self.init_done.clone(),
            cooldown: self.deferred_failure.clone(),
            armed: true,
            restore: restore_for_guard,
        };

        // Third clone, for the protocol-version fallback below (HTTP only)
        let restore_for_fallback = restorable_http_transport(&pending);

        let handshake_start = std::time::Instant::now();
        let mut protocol_version = REQUESTED_PROTOCOL_VERSION;
        // A `headers_helper` runs once per connection: the fallback below reuses what it printed.
        let mut helper_headers = None;
        let mut result = self
            .try_handshake(
                pending,
                protocol_version.clone(),
                HandshakeProbe::Discover,
                &mut helper_headers,
            )
            .await;

        // An HTTP server that cannot hold a session initialised at the requested version gets one
        // more `initialize`, at the widely-deployed fallback. Spec-wise a server that negotiates
        // DOWN in its `initialize` reply should then accept requests carrying
        // `MCP-Protocol-Version: <negotiated>`. GitHub's hosted server
        // (api.githubcopilot.com/mcp, observed 2026-09-12) answers 200 to a 2026-07-28 `initialize`,
        // negotiates to 2025-11-25, then rejects every request on that session - starting with
        // rmcp's own `notifications/initialized` - with `400 invalid session`, so the handshake
        // fails inside `serve` and the negotiated version is never observable here. Initialising
        // at 2025-11-25 gives a working session. One extra `initialize`, only after a failure that
        // is not a timeout; a server that speaks the requested version pays nothing. The
        // `server/discover` probe is not repeated: a server that answered `initialize` at all has
        // already shown it is a legacy server.
        //
        // LOAD-BEARING for everything that budgets around a handshake — today the waiter park
        // above and `Self::get_tool_registrations`, both sized on `handshake_worst_case_secs()`.
        // This retry costs a SECOND full `startup_timeout_sec`, so ONE attempt is bounded by
        // probe + 2 * startup (10 + 30 + 30 = 70 s at the defaults), which is what
        // `version_fallback_secs()` accounts for.
        //
        // The `!Timeout` gate does NOT cut that to one `handshake_budget_secs()`. It only
        // suppresses the retry when the legacy phase runs its window out: `serve_legacy` maps
        // everything that fails BEFORE the window expires to `McpError::HandshakeFailed`, so a
        // legacy failure at `startup_timeout_sec - ε` — a 401, a dropped connection, a malformed
        // reply — still fires it, and probe + startup + a second startup is reachable. (An earlier
        // revision of this comment claimed the opposite; it was wrong, and its own worked example
        // contradicted it.) Widening the gate to retry after a timeout would not change the bound
        // either, but it would make the 70 s worst case the COMMON case for a hung server.
        if let Some(retry_transport) = restore_for_fallback
            && let Err(err) = &result
            && !matches!(err, McpError::Timeout { .. })
        {
            // A deadline-driven caller sized `startup_timeout_sec` so the FIRST attempt fits its
            // deadline; the retry gets the remainder. Without that clamp the bind path's HTTP
            // worst case is `2 * deadline - probe` against a `deadline`-long drive, and the
            // drive's cancellation — not this client — reports the failure, as the generic
            // "MCP discovery timed out after Ns" for a server that had a specific error to give.
            let retry_window = self.remaining_handshake_window(handshake_start.elapsed());
            if retry_window.is_some_and(|window| window.is_zero()) {
                tracing::info!(
                    server = %self.server_name,
                    error = %err.safe_detail(),
                    "handshake deadline spent; keeping the first attempt's error instead of \
                     starting a protocol-version fallback that cannot finish"
                );
            } else {
                tracing::info!(
                    server = %self.server_name,
                    requested = REQUESTED_PROTOCOL_VERSION.as_str(),
                    fallback = FALLBACK_PROTOCOL_VERSION.as_str(),
                    error = %err.safe_detail(),
                    "MCP handshake failed at the requested protocol version; retrying at the fallback"
                );
                protocol_version = FALLBACK_PROTOCOL_VERSION;
                result = self
                    .handshake_within(
                        retry_window,
                        self.try_handshake(
                            retry_transport,
                            protocol_version.clone(),
                            HandshakeProbe::Skip,
                            &mut helper_headers,
                        ),
                    )
                    .await;
            }
        }

        if let Some(outcome) = &helper_headers {
            *self.headers_helper_outcome.lock() =
                Some(outcome.as_ref().map(|_| ()).map_err(Clone::clone));
        }
        let handshake_elapsed = handshake_start.elapsed().as_micros() as u64;
        tracing::info!(target: fuigo_telemetry::instrumentation::TARGET, event = "timing", name = "mcp_try_handshake", elapsed_us = handshake_elapsed);
        // On handshake failure, if we have an auth_manager, try refreshing the token and retrying once
        // Handles expired access tokens loaded from disk: the handshake fails at the transport layer before rmcp's transparent 401 refresh kicks in
        // We attempt refresh on any failure (not just auth errors): the cost is low
        // Also, error strings from different MCP servers are not reliable to match
        if result.is_err()
            && let (Some(auth_mgr), Some(config)) = (&self.auth_manager, &self.http_config)
        {
            // Same deadline remainder as the fallback above, and it covers the REFRESH too: the
            // refresh POST and `build_oauth_http_client`'s `AuthorizationManager` construction
            // are the two awaits `OAUTH_REFRESH_RETRY_ALLOWANCE_SECS` only approximates, so a
            // deadline-driven caller bounds them here or not at all.
            let retry_window = self.remaining_handshake_window(handshake_start.elapsed());
            if retry_window.is_some_and(|window| window.is_zero()) {
                tracing::info!(
                    server = %self.server_name,
                    "handshake deadline spent; skipping the OAuth refresh-and-retry"
                );
            } else {
                tracing::info!(
                    server = %self.server_name,
                    "Handshake failed, attempting token refresh and retry"
                );
                // `None` = the refresh did not succeed, so the first attempt's error stands.
                let refresh_and_retry = async {
                    // `Some(true)` refreshed; `Some(false)` not refreshed; `None` not even tried because the
                    // authorization server metadata could not be fetched.
                    let refreshed = {
                        let mut mgr = auth_mgr.lock().await;
                        let ready =
                            crate::oauth::ensure_oauth_ready(&self.server_name, &mut mgr).await;
                        if ready.hydrated {
                            Some(crate::http_policy::refresh_logged(&mgr, &self.server_name).await)
                        } else if ready
                            .discovery
                            .as_ref()
                            .is_err_and(crate::oauth::metadata_unavailable)
                        {
                            None
                        } else {
                            Some(false)
                        }
                    };
                    match refreshed {
                        Some(true) => {}
                        Some(false) => return None,
                        // P151 (B33): a saved login that only waits for metadata is a connection problem to retry,
                        // not a request to sign in again. Nothing was refreshed and the login is kept.
                        None if stored_login_awaits_metadata(&self.server_name, &config.url)
                            .await =>
                        {
                            tracing::warn!(
                                server = %self.server_name,
                                "Saved OAuth login kept; the authorization server metadata could not be fetched, will retry"
                            );
                            return Some(Err(McpError::Unreachable {
                                server: self.server_name.to_string(),
                            }));
                        }
                        None => return None,
                    }
                    let retry_transport = PendingTransport::HttpAuth {
                        config: config.clone(),
                        auth_manager: auth_mgr.clone(),
                    };
                    // A fresh token can turn a probe rejection into a modern session, so probe again
                    Some(
                        self.try_handshake(
                            retry_transport,
                            protocol_version,
                            HandshakeProbe::Discover,
                            &mut None,
                        )
                        .await,
                    )
                };
                let retried = match retry_window {
                    Some(window) => tokio::time::timeout(window, refresh_and_retry)
                        .await
                        .unwrap_or_else(|_| {
                            Some(Err(McpError::timeout(&self.server_name, window)))
                        }),
                    None => refresh_and_retry.await,
                };
                if let Some(outcome) = retried {
                    result = outcome;
                }
            }
        }

        // Snapshot the event sender before we commit Ready/Pending/Empty under the lock
        // We want to emit `HandshakeFailed` (on `Err`) or signal the dispatcher to set status=ready (on `Ok`) AFTER releasing the state lock
        // That way a `state.lock().await` inside the dispatcher (should one ever exist; none today) can't deadlock
        //
        // The snapshot reads through the SHARED `Arc<Mutex<...>>` slot
        // `acp_session.rs` wires [`Self::set_event_tx`] BEFORE invoking `get_tool_registrations`
        // With that ordering the snapshot picks up the sender even for the very first handshake
        let event_tx = self.event_tx_clone();

        let outcome = {
            let mut guard = self.state.lock().await;
            init_guard.armed = false;
            if !matches!(&*guard, ClientState::Initializing) {
                return Err(McpError::ClientError(
                    "MCP transport closed during initialization".into(),
                ));
            }
            match result {
                Ok(service) => {
                    let service = Arc::new(service);
                    *self.ready_since.lock() = Some(tokio::time::Instant::now());
                    *self.closed_at.lock() = None;
                    self.deferred_failure.lock().take();
                    *guard = ClientState::Ready {
                        service: service.clone(),
                        _connected: fuigo_telemetry::activity::MCP_SERVERS_CONNECTED.enter(),
                    };
                    tracing::info!(
                        server = %self.server_name,
                        "MCP server initialized successfully"
                    );
                    Ok(service)
                }
                Err(e) => {
                    // A refused start is not a failed one: no cool-down, so a trust given back works at once.
                    let mut failure = self.deferred_failure.lock();
                    if matches!(&e, McpError::SpawnFailed { source, .. } if source.get_ref().is_some_and(|e| e.is::<StartRefused>()))
                    {
                        failure.take();
                    } else if failure.is_some()
                        || matches!(restore, Some(PendingTransport::Deferred(_)))
                    {
                        *failure = Some((tokio::time::Instant::now(), e.safe_detail()));
                    }
                    *guard = match restore {
                        Some(transport) => ClientState::Pending(transport),
                        None => ClientState::Empty,
                    };
                    if self.pooled {
                        tracing::warn!("Shared server failed to start");
                    } else {
                        tracing::warn!(
                            server = %self.server_name,
                            error = %e.safe_detail(),
                            "MCP server init failed"
                        );
                    }
                    Err(e)
                }
            }
        };
        // Wake parked callers AFTER releasing the state lock so they observe the freshly-stored Ready/Pending/Empty value
        self.init_done.notify_waiters();

        // Notify the session-actor StatusDispatcher of the handshake outcome, AFTER releasing the state lock
        // Best-effort: if the receiver is gone (dispatcher torn down, subagent without wiring) the send fails silently
        // The dispatcher is the only path that turns these into ACP pushes; see the `client_event_tx` field on `McpState`
        if let Some(tx) = &event_tx {
            match &outcome {
                Ok(_) => {
                    let _ = tx.send(self.owned_event(McpClientEvent::Ready {
                        server: self.server_name.clone(),
                    }));
                    if self.starts_on_first_use() {
                        let _ = tx.send(self.owned_event(McpClientEvent::ToolsAvailable {
                            server: self.server_name.clone(),
                            notice: None,
                        }));
                    }
                }
                Err(e) => {
                    let _ = tx.send(self.owned_event(McpClientEvent::HandshakeFailed {
                        server: self.server_name.clone(),
                        reason: if self.pooled {
                            "Shared server failed to start".to_owned()
                        } else {
                            e.safe_detail()
                        },
                        failure: self.start_failure_kind(e),
                    }));
                }
            }
        }
        outcome
    }

    /// Run the MCP handshake (no lock held).
    ///
    /// Every transport that can rebuild itself (all but stdio) first probes for a 2026-07-28
    /// session-less server with `server/discover` and, when the server turns out to be legacy,
    /// runs the `initialize` handshake naming `protocol_version` on a fresh transport
    /// (`HandshakeProbe::Discover`). `HandshakeProbe::Skip` runs only the legacy phase: the
    /// protocol-version retry in [`Self::ensure_initialized`] already knows the server is legacy.
    #[tracing::instrument(
        name = "mcp.serve",
        skip_all,
        parent = None,
        fields(server = %self.server_name)
    )]
    async fn try_handshake(
        &self,
        pending: PendingTransport,
        protocol_version: rmcp::model::ProtocolVersion,
        probe: HandshakeProbe,
        helper_headers: &mut Option<
            Result<Vec<(String, String)>, crate::headers_helper::HeadersHelperError>,
        >,
    ) -> Result<rmcp::service::RunningService<RoleClient, FuigoClientHandler>, McpError> {
        let name = &self.server_name;

        match pending {
            // Stdio stays on the legacy `initialize`-only handshake. Probing it is unsafe on two counts: a slow-starting server can answer the abandoned `server/discover` after rmcp has already sent
            // `initialize` on the SAME byte stream, and rmcp rejects that late response as uncorrelated; and unlike the other transports the child process cannot be rebuilt here for a clean fallback.
            // Modern-only stdio servers stay unsupported until rmcp tolerates late responses to abandoned requests.
            PendingTransport::Stdio(process) => self.serve_legacy(*process, protocol_version).await,
            PendingTransport::Deferred(recipe) => {
                let process = spawn_stdio(&recipe, self.startup_timeout_sec).await?;
                if let Some(refusal) = self.deferred_start_revoked(&recipe).await {
                    drop(process);
                    return Err(refusal);
                }
                self.serve_legacy(process, protocol_version).await
            }
            PendingTransport::Http(config) => {
                // One reqwest client for both phases: the probe and the legacy transports stay separate rmcp sessions, but share the connection pool, so a responsive legacy server doesn't pay a second TCP+TLS setup.
                let http_client = Self::build_http_client(
                    &config,
                    name,
                    self.warn_budget.clone(),
                    helper_headers,
                )
                .await?;
                self.probe_then_legacy(
                    || {
                        StreamableHttpClientTransport::with_client(
                            http_client.clone(),
                            StreamableHttpClientTransportConfig::with_uri(config.url.as_str()),
                        )
                    },
                    protocol_version,
                    probe,
                )
                .await
            }
            PendingTransport::HttpAuth {
                config,
                auth_manager,
            } => {
                let http_client = self.build_oauth_http_client(&config, &auth_manager).await?;
                self.probe_then_legacy(
                    || {
                        StreamableHttpClientTransport::with_client(
                            http_client.clone(),
                            StreamableHttpClientTransportConfig::with_uri(config.url.as_str()),
                        )
                    },
                    protocol_version,
                    probe,
                )
                .await
            }
            PendingTransport::Acp { server_id, invoker } => {
                self.probe_then_legacy(
                    || self.build_acp_transport(server_id.clone(), &invoker),
                    protocol_version,
                    probe,
                )
                .await
            }
        }
    }

    /// Probe for a modern server, then run the legacy handshake on a fresh transport when the probe says "legacy". Shared by every transport that can rebuild its transport (all but stdio).
    /// When both phases fail, the probe's error is warned alongside the legacy error so diagnostics show the whole story, while [`McpError`] carries only the legacy error (the actionable one for a legacy-majority world).
    async fn probe_then_legacy<T, E, A>(
        &self,
        mut make_transport: impl FnMut() -> T,
        protocol_version: rmcp::model::ProtocolVersion,
        probe: HandshakeProbe,
    ) -> Result<rmcp::service::RunningService<RoleClient, FuigoClientHandler>, McpError>
    where
        T: rmcp::transport::IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let probe_failure = match probe {
            HandshakeProbe::Skip => None,
            HandshakeProbe::Discover => match self.probe_modern(make_transport()).await? {
                ProbeVerdict::Modern(service) => return Ok(*service),
                ProbeVerdict::Legacy { probe_error } => Some(probe_error),
            },
        };
        let result = self.serve_legacy(make_transport(), protocol_version).await;
        if let (Err(legacy_error), Some(probe_error)) = (&result, probe_failure) {
            tracing::warn!(
                server = %self.server_name,
                %probe_error,
                legacy_error = %legacy_error.safe_detail(),
                "both handshake phases failed (surfacing the legacy error)"
            );
        }
        result
    }

    /// Cap on the `server/discover` probe phase. Mirrors rmcp's private
    /// `DEFAULT_AUTO_DISCOVER_TIMEOUT` so a server that swallows the probe
    /// (never answers unknown methods) costs at most this much extra startup latency before the legacy handshake runs with its full budget.
    pub(crate) const DISCOVER_PROBE_TIMEOUT_SECS: u64 = 10;

    /// Timeout of the `server/discover` probe phase: [`Self::DISCOVER_PROBE_TIMEOUT_SECS`],
    /// shrunk to the startup budget when that is shorter. Never skipped: 2026-07-28-era servers
    /// reject every `tools/call` on a legacy session, so a short budget must still probe.
    fn probe_timeout_secs(&self) -> u64 {
        Self::DISCOVER_PROBE_TIMEOUT_SECS
            .min(self.startup_timeout_sec)
            .max(1)
    }

    /// The probe phase's contribution to a budget: zero for stdio, which
    /// [`Self::try_handshake`] sends straight to [`Self::serve_legacy`] with no probe.
    /// Reserving a probe window for stdio would silently shorten its `initialize` window on
    /// every deadline-driven caller.
    fn probe_phase_secs(&self) -> u64 {
        match self.transport_kind {
            TransportKind::Stdio => 0,
            TransportKind::Acp | TransportKind::Http => self.probe_timeout_secs(),
        }
    }

    /// Worst-case wall time of one [`Self::try_handshake`] attempt: the probe phase (where the transport runs one) plus the legacy phase's full startup budget. Anything that waits on a handshake holder must use this bound, not `startup_timeout_sec` alone — a swallowed probe legitimately keeps the holder busy past the startup budget.
    fn handshake_budget_secs(&self) -> u64 {
        self.startup_timeout_sec
            .saturating_add(self.probe_phase_secs())
    }

    /// Allowance for the protocol-version fallback retry inside [`Self::ensure_initialized`]: a
    /// second legacy `initialize` at [`FALLBACK_PROTOCOL_VERSION`], on a fresh transport, with the
    /// full `startup_timeout_sec`. Zero for stdio/ACP, whose transports are not rebuildable
    /// ([`restorable_http_transport`] returns `None`, so the retry cannot fire).
    ///
    /// This keys on [`Self::transport_kind`] — the SAME classification
    /// [`restorable_http_transport`] gates the retry on — so the allowance cannot say "no
    /// fallback" while the retry fires. (It used to key on `http_config.is_some()`, which is a
    /// different fact about a client: [`McpClient::stub`] holds an HTTP pending transport with
    /// no `http_config`, and any future constructor could do the same.)
    ///
    /// One `ensure_initialized` ATTEMPT is therefore bounded by probe + 2 × startup, not by
    /// [`Self::handshake_budget_secs`]: that retry's gate is `!matches!(err, McpError::Timeout
    /// { .. })`, and [`Self::serve_legacy`] returns [`McpError::HandshakeFailed`] — never
    /// `Timeout` — for everything that fails BEFORE the window expires, so a legacy phase that
    /// fails at `startup_timeout_sec - ε` still fires it. At the 30 s default that is
    /// 10 + 30 + 30 = 70 s.
    fn version_fallback_secs(&self) -> u64 {
        match self.transport_kind {
            TransportKind::Http => self.startup_timeout_sec,
            TransportKind::Stdio | TransportKind::Acp => 0,
        }
    }

    /// Worst case for [`Self::ensure_initialized`]: one attempt (probe + legacy + the
    /// protocol-version fallback, [`Self::version_fallback_secs`]), or for an OAuth-capable client
    /// a failed attempt, a token refresh, and a full retry.
    ///
    /// The OAuth retry runs AFTER the protocol-version fallback block and is a single
    /// [`Self::try_handshake`], so it costs one [`Self::handshake_budget_secs`], not another
    /// attempt-with-fallback.
    ///
    /// Everything that puts a timeout around a handshake — the waiter park below, and
    /// [`Self::get_tool_registrations`] — must be sized on THIS, not on
    /// [`Self::handshake_budget_secs`].
    ///
    /// A [`Self::handshake_deadline_sec`] caps the result, because it caps the thing being
    /// measured: [`Self::ensure_initialized`] runs its retries inside whatever the deadline has
    /// left, so no run of it can exceed the deadline.
    fn handshake_worst_case_secs(&self) -> u64 {
        // The OAuth refresh-and-retry keys on the same `(auth_manager, http_config)` pair the
        // retry in `ensure_initialized` does, and that retry builds its own `HttpAuth` transport.
        let one_attempt = self
            .handshake_budget_secs()
            .saturating_add(self.version_fallback_secs());
        let unbounded = if self.auth_manager.is_some() && self.http_config.is_some() {
            one_attempt
                .saturating_add(Self::OAUTH_REFRESH_RETRY_ALLOWANCE_SECS)
                .saturating_add(self.handshake_budget_secs())
        } else {
            one_attempt
        };
        match self.handshake_deadline_sec {
            Some(deadline_secs) => {
                unbounded.min(deadline_secs.max(Self::MIN_HANDSHAKE_DEADLINE_SECS))
            }
            None => unbounded,
        }
    }

    /// Head start a deadline-driven caller's retry window gives up so the CALLER can observe this
    /// client's own error: [`Self::handshake_deadline_margin_secs`] never goes below this.
    const MIN_HANDSHAKE_DEADLINE_MARGIN_SECS: u64 = 2;

    /// How much of a caller's deadline a handshake RETRY leaves unused.
    ///
    /// The retry window is measured from this client's handshake start, but the caller's
    /// deadline is absolute and started EARLIER — before the child was spawned / the client was
    /// built / the task was even scheduled. A retry that hangs runs to exactly
    /// `handshake start + deadline - margin`, so the margin is the entire slack between this
    /// client's own error and the caller's generic timeout, and it has to cover that startup
    /// latency. A fixed 1 s did not: under a loaded runtime (the fuigo-workspace lib at 16 test
    /// threads) the latency alone exceeded it and the error arrived at 8.8 s against an 8 s
    /// deadline, as the generic "MCP discovery timed out" the whole clamp exists to prevent.
    ///
    /// A quarter of the deadline (at least [`Self::MIN_HANDSHAKE_DEADLINE_MARGIN_SECS`]) is
    /// cheap: it is taken out of a RETRY only, never out of the first attempt, and only bites
    /// when the first attempt already burned most of the deadline. A fast-failing first attempt
    /// (the GitHub 400-invalid-session case the fallback exists for) still gets its full
    /// `startup_timeout_sec` retry at the shipped 30 s deadline: margin 7, so the window only
    /// drops below the 20 s startup budget once the first attempt took more than 3 s.
    fn handshake_deadline_margin_secs(deadline_secs: u64) -> u64 {
        (deadline_secs / 4).max(Self::MIN_HANDSHAKE_DEADLINE_MARGIN_SECS)
    }

    /// The window a handshake RETRY gets, given how much of one [`Self::ensure_initialized`] has
    /// already elapsed. `None` means "no deadline configured, run unbounded" (the ordinary config
    /// path, where each phase carries its own timeout and nothing outside is waiting to cancel).
    /// `Some(ZERO)` means the deadline is spent and the retry must be skipped.
    fn remaining_handshake_window(
        &self,
        elapsed: std::time::Duration,
    ) -> Option<std::time::Duration> {
        self.handshake_deadline_sec.map(|secs| {
            std::time::Duration::from_secs(
                secs.saturating_sub(Self::handshake_deadline_margin_secs(secs)),
            )
            .saturating_sub(elapsed)
        })
    }

    /// Run a handshake retry inside [`Self::remaining_handshake_window`], mapping an elapsed
    /// window onto this server's own [`McpError::Timeout`] — the point of the bound is that the
    /// client, not the caller's deadline, is what reports the failure.
    async fn handshake_within<F>(
        &self,
        window: Option<std::time::Duration>,
        attempt: F,
    ) -> F::Output
    where
        F: std::future::Future<
                Output = Result<
                    rmcp::service::RunningService<RoleClient, FuigoClientHandler>,
                    McpError,
                >,
            >,
    {
        match window {
            Some(window) => tokio::time::timeout(window, attempt)
                .await
                .unwrap_or_else(|_| Err(McpError::timeout(&self.server_name, window))),
            None => attempt.await,
        }
    }

    /// Waiter allowance for the token-refresh interlude between an OAuth client's two handshake
    /// attempts: metadata/credential hydration is bounded by [`OAUTH_DISCOVERY_TIMEOUT`]-sized
    /// steps, plus the refresh POST itself.
    ///
    /// TWO awaits in that interlude are outside every phase timeout, and this allowance is a
    /// nominal-path figure for both rather than a bound on either:
    /// 1. The refresh POST. It is not deadline-free — `AuthorizationManager` rides
    ///    [`crate::http_policy`]'s `CheckedOAuthClient`, whose reqwest clients are built with
    ///    `.timeout(Duration::from_secs(30))` — but one REQUEST capped at 30 s is already twice
    ///    this allowance, and a refresh is not necessarily one request.
    /// 2. [`Self::build_oauth_http_client`]'s `crate::http_policy::auth_manager(..)` await,
    ///    which constructs rmcp's `AuthorizationManager` (metadata discovery). It runs once per
    ///    [`Self::try_handshake`] on an `HttpAuth` transport — up to THREE times per
    ///    [`Self::ensure_initialized`]: the first attempt, the protocol-version fallback, and
    ///    this OAuth retry — and none of it is counted here.
    ///
    /// A pathological OAuth interlude can therefore still outlast a waiter sized on
    /// [`Self::handshake_worst_case_secs`]. That predates the probe split (at v1.0.19 the same
    /// awaits sat outside a `startup + 1` park), and closing it fully needs a total deadline
    /// inside rmcp's refresh. A [`Self::handshake_deadline_sec`] does close it for the callers
    /// that set one, since the whole retry runs inside the deadline's remainder.
    const OAUTH_REFRESH_RETRY_ALLOWANCE_SECS: u64 = 15;

    /// Smallest whole-second deadline that holds both handshake phases (one second each).
    pub const MIN_HANDSHAKE_DEADLINE_SECS: u64 = 2;

    /// Largest `startup_timeout_sec` that leaves a PROBING transport's first handshake attempt
    /// (probe + legacy, [`Self::handshake_budget_secs`]) inside `deadline_secs`.
    /// Short deadlines split evenly between the probe and the legacy phase, since the probe
    /// timeout tracks the startup budget ([`Self::probe_timeout_secs`]).
    /// Deadlines under [`Self::MIN_HANDSHAKE_DEADLINE_SECS`] cannot hold both phases; they get the
    /// minimum budget and the caller's outer deadline fires first.
    ///
    /// This is the probing half of `Self::startup_within_deadline`, which is what
    /// deadline-driven callers actually want: stdio runs no probe and must not have a probe
    /// window carved out of its `initialize`.
    pub fn max_startup_within_deadline(deadline_secs: u64) -> u64 {
        let deadline_secs = deadline_secs.max(Self::MIN_HANDSHAKE_DEADLINE_SECS);
        if deadline_secs >= Self::DISCOVER_PROBE_TIMEOUT_SECS.saturating_mul(2) {
            deadline_secs - Self::DISCOVER_PROBE_TIMEOUT_SECS
        } else {
            deadline_secs / 2
        }
    }

    /// The startup budget a `deadline_secs` deadline leaves THIS transport's legacy phase.
    ///
    /// Stdio gets the whole deadline: [`Self::try_handshake`] runs no probe for it, so reserving
    /// [`Self::DISCOVER_PROBE_TIMEOUT_SECS`] would just shorten its `initialize` window (the
    /// cold-start `npx`/`uvx` case) for a phase it never runs. Probing transports get
    /// [`Self::max_startup_within_deadline`].
    ///
    /// Note what this function does NOT try to do: squeeze the protocol-version fallback in too.
    /// On HTTP that would mean `(deadline - probe) / 2` — 10 s of `initialize` at a 30 s
    /// deadline, a third of what v1.0.19 gave, which trades this regression for a worse one. The
    /// fallback is instead bounded by the deadline's REMAINDER in [`Self::ensure_initialized`],
    /// so the first attempt keeps its full window and the total still fits.
    fn startup_within_deadline(deadline_secs: u64, kind: TransportKind) -> u64 {
        match kind {
            TransportKind::Stdio => deadline_secs.max(1),
            TransportKind::Acp | TransportKind::Http => {
                Self::max_startup_within_deadline(deadline_secs)
            }
        }
    }

    /// Phase 1: probe `server/discover` so 2026-07-28 (SEP-2575 session-less) servers are
    /// negotiated the only way they can be: they never answer `initialize`.
    /// [`ProbeVerdict::Legacy`] means "run the legacy handshake on a fresh transport". Every probe outcome showing the SERVER was reached maps there: immediate rejections (correlated JSON-RPC errors like method-not-found, the middleware 4xx shapes rmcp classifies itself, and non-JSON 5xx / SSE error events surfaced as transport errors) fall back at once, while servers that ACCEPT the probe but never answer it
    /// fall back after the probe timeout.
    /// Connect-phase failures are the exception: the probe never reached a server, so a legacy attempt against the same endpoint would only double the time-to-error on a blackholed host. Those surface as `Err` directly, through the same typed/message classification
    /// [`McpError::is_connect_failure`] uses.
    async fn probe_modern<T, E, A>(&self, transport: T) -> Result<ProbeVerdict, McpError>
    where
        T: rmcp::transport::IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let probe_timeout = std::time::Duration::from_secs(self.probe_timeout_secs());
        // The `ClientConfig` protocol version is irrelevant to a discover probe: the lifecycle
        // names its preferred versions itself, and rmcp stamps the negotiated one per request.
        let handler = self.make_client_handler(REQUESTED_PROTOCOL_VERSION);
        let lifecycle = ClientLifecycleMode::Discover {
            preferred_versions: vec![rmcp::model::ProtocolVersion::V_2026_07_28],
        };
        match tokio::time::timeout(
            probe_timeout,
            handler.serve_with_lifecycle(transport, lifecycle),
        )
        .await
        {
            Ok(Ok(service)) => Ok(ProbeVerdict::Modern(Box::new(service))),
            Ok(Err(source)) => {
                let error = McpError::HandshakeFailed {
                    server: self.server_name.to_string(),
                    source: Box::new(source),
                };
                if error.is_connect_failure() {
                    return Err(error);
                }
                let probe_error = error.safe_detail();
                tracing::debug!(
                    server = %self.server_name,
                    %probe_error,
                    "server/discover probe failed; falling back to the legacy initialize handshake"
                );
                Ok(ProbeVerdict::Legacy { probe_error })
            }
            Err(_) => {
                tracing::debug!(
                    server = %self.server_name,
                    "server/discover probe timed out; falling back to the legacy initialize handshake"
                );
                Ok(ProbeVerdict::Legacy {
                    probe_error: format!(
                        "server/discover probe timed out after {}s",
                        probe_timeout.as_secs()
                    ),
                })
            }
        }
    }

    /// Phase 2 (and the only phase for stdio): the legacy `initialize` handshake, on its own fresh
    /// transport with the full `startup_timeout_sec`. Its failure is surfaced directly (never
    /// wrapped in a fallback-specific error), so the auth and transport classifiers on
    /// [`McpError::HandshakeFailed`] see the same errors they saw before the probe existed.
    ///
    /// The probe phase does not erode this window, but it does not follow that
    /// `startup_timeout_sec` keeps its pre-probe MEANING for every caller: a caller that hands
    /// the client an outer deadline ([`Self::startup_within_deadline`], today the bind path)
    /// leaves a PROBING transport's legacy phase `deadline - DISCOVER_PROBE_TIMEOUT_SECS`, so a
    /// 30 s deadline leaves 20 s here rather than 30. (Stdio is unaffected: it runs no probe and
    /// gets the whole deadline.) A legacy HTTP/ACP server that ACCEPTS `server/discover` and
    /// never answers it — non-conformant; a legacy SDK answers method-not-found at once — and
    /// then needs 20-30 s for `initialize` connects at 30 s of raw startup budget but not at a
    /// 30 s deadline. Upstream has the identical formula and default, and the probe is not
    /// skippable (2026-07-28 session-less servers reject every `tools/call` on a legacy session).
    ///
    /// The lever differs by path, and only one of the two is an OPERATOR's:
    /// - ordinary config path: `mcp_startup_timeout_secs` and friends, resolved in fuigo-shell
    ///   (`requirements.toml [mcp].startup_timeout_sec` > `MCP_TIMEOUT` >
    ///   `FUIGO_MCP_STARTUP_TIMEOUT_SECS` > `config.toml [mcp]` > remote settings) and injected
    ///   through `McpClientTimeoutOverrides::startup_timeout_sec`.
    /// - bind path: the discovery deadline, and that is an EMBEDDER's lever, not an operator's.
    ///   Nothing in this repo calls `BindMcpConfig::with_discovery_timeout` outside tests, and
    ///   fuigo-shell's resolver never reaches fuigo-workspace. What the deadline does reach is
    ///   `handshake_deadline_sec`, which only CAPS the resolved budget — so a `_meta`
    ///   `startup_timeout_ms` below the cap still wins, where the old bind-path
    ///   `startup_timeout_sec` override beat everything.
    /// The `initialize` names `protocol_version`: `REQUESTED_PROTOCOL_VERSION` on the first
    /// attempt, `FALLBACK_PROTOCOL_VERSION` on the retry [`Self::ensure_initialized`] makes for an
    /// HTTP server that rejects the requested version's session.
    async fn serve_legacy<T, E, A>(
        &self,
        transport: T,
        protocol_version: rmcp::model::ProtocolVersion,
    ) -> Result<rmcp::service::RunningService<RoleClient, FuigoClientHandler>, McpError>
    where
        T: rmcp::transport::IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let timeout = std::time::Duration::from_secs(self.startup_timeout_sec);
        let handler = self.make_client_handler(protocol_version);
        tokio::time::timeout(
            timeout,
            handler.serve_with_lifecycle(transport, ClientLifecycleMode::Initialize),
        )
        .await
        .map_err(|_| McpError::timeout(&self.server_name, timeout))?
        .map_err(|e| {
            if self.pooled {
                McpError::ClientError("Shared server failed to start".into())
            } else {
                McpError::HandshakeFailed {
                    server: self.server_name.to_string(),
                    source: Box::new(e),
                }
            }
        })
    }

    fn build_acp_transport(
        &self,
        server_id: String,
        invoker: &Arc<dyn crate::acp_transport::AcpReverseInvoker>,
    ) -> crate::acp_transport::AcpBridgeTransport {
        // Per-reverse-call backstop on `fuigo/mcp/sdk_call`: the largest of the startup, tool and per-tool timeouts
        // It never undercuts the real outer bound: the handshake is bounded per phase in `try_handshake`
        // Tool calls are bounded by `tool_timeout_for` in `try_call_tool`
        // The bridge forwards raw JSON-RPC without the tool name, so it must allow the longest per-tool override
        let longest_tool = self
            .tool_timeouts
            .values()
            .copied()
            .fold(self.tool_timeout_sec, u64::max);
        let invoke_timeout =
            std::time::Duration::from_secs(self.startup_timeout_sec.max(longest_tool));
        crate::acp_transport::acp_bridge_transport(server_id, Arc::clone(invoker), invoke_timeout)
    }

    /// OAuth flavor of [`Self::build_http_client`]: one shared, cloneable
    /// client for both handshake phases, with per-request `Authorization`
    /// injected by the shared [`rmcp::transport::auth::AuthClient`].
    async fn build_oauth_http_client(
        &self,
        config: &HttpConfig,
        auth_manager: &Arc<tokio::sync::Mutex<rmcp::transport::auth::AuthorizationManager>>,
    ) -> Result<
        crate::mcp_http_client::McpHttpClient<rmcp::transport::auth::AuthClient<reqwest::Client>>,
        McpError,
    > {
        let name = &self.server_name;
        // Local app endpoints skip OAuth outright (`start_mcp_server`
        // routes them to `NoOauthSupport`), so this transport must
        // never see one — its client is built without the local
        // no-proxy/no-redirect hardening.
        debug_assert!(
            !config.local_agent_endpoint,
            "a local agent endpoint must not reach the OAuth transport"
        );
        // Authorization is injected per-request by `AuthClient`, never
        // carried in `default_headers`.
        let mut headers = parse_config_headers(
            name,
            "oauth-transport",
            config
                .headers
                .iter()
                .filter(|(key, _)| !key.eq_ignore_ascii_case("Authorization"))
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        apply_user_agent_policy(&mut headers, name, &config.url);
        // reqwest 0.13; the policy chokepoint is typed for 0.12 and cannot wrap this builder.
        #[allow(clippy::disallowed_methods)]
        let http_client = with_extra_root_certificates(
            fuigo_extra_ca::proxy_gate!(reqwest::Client::builder())
                .default_headers(headers)
                .connect_timeout(HTTP_CONNECT_TIMEOUT),
        )
        .build()
        .map_err(|e| McpError::ClientError(format!("Failed to build HTTP client: {e}")))?;
        // `AuthClient::new` wants an owned manager, but ours is shared (`Arc`) with the OAuth flow
        // The struct is non_exhaustive, so build with a throwaway manager and swap in the shared one
        let placeholder_manager = crate::http_policy::auth_manager(config.url.as_str())
            .await
            .map_err(|e| McpError::ClientError(format!("Failed to build OAuth client: {e}")))?;
        let mut auth_client =
            rmcp::transport::auth::AuthClient::new(http_client, placeholder_manager);
        auth_client.auth_manager = auth_manager.clone();
        let mcp_http_client = crate::mcp_http_client::McpHttpClient::new(
            auth_client,
            name.as_str(),
            self.warn_budget.clone(),
        );
        Ok(mcp_http_client)
    }

    fn make_client_info(
        server_name: &str,
        advertise_elicitation: bool,
        protocol_version: rmcp::model::ProtocolVersion,
    ) -> ClientConfig {
        use rmcp::model::{
            ElicitationCapability, FormElicitationCapability, UrlElicitationCapability,
        };

        let mut extensions = rmcp::model::ExtensionCapabilities::new();
        extensions.insert(
            "io.modelcontextprotocol/ui".to_string(),
            serde_json::from_value(serde_json::json!({
                "mimeTypes": ["text/html;profile=mcp-app"]
            }))
            .unwrap_or_default(),
        );
        let mut capabilities = ClientCapabilities::default();
        capabilities.extensions = Some(extensions);
        if advertise_elicitation {
            capabilities.elicitation = Some(
                ElicitationCapability::new()
                    .with_form(FormElicitationCapability::new().with_schema_validation(true))
                    .with_url(UrlElicitationCapability::new()),
            );
        }
        ClientConfig::new(
            capabilities,
            Implementation::new(
                format!("fuigo-shell-{server_name}"),
                fuigo_version::VERSION.to_string(),
            ),
        )
        // `REQUESTED_PROTOCOL_VERSION` on the first legacy `initialize`; `FALLBACK_PROTOCOL_VERSION`
        // on the HTTP retry (see `ensure_initialized`). 2026-07-28 session-less servers are
        // negotiated via `server/discover` instead (see `probe_modern`). The explicit setter must
        // remain so a future rmcp bump cannot silently move the wire.
        .with_protocol_version(protocol_version)
    }

    /// Build the [`FuigoClientHandler`] that drives `client.serve_with_lifecycle(...)`.
    ///
    /// The handler holds a **clone of `Arc<Mutex<Option<Sender>>>`**, not a snapshot, so a later [`Self::set_event_tx`] reaches the live handler.
    fn make_client_handler(
        &self,
        protocol_version: rmcp::model::ProtocolVersion,
    ) -> FuigoClientHandler {
        let mut info = Self::make_client_info(
            &self.server_name,
            !self.pooled && !self.is_acp() && self.elicitation_tx.lock().is_some(),
            protocol_version,
        );
        if self.pooled {
            info.capabilities = ClientCapabilities::default();
        }
        FuigoClientHandler {
            info,
            server_name: self.server_name.clone(),
            notify_tx: Arc::clone(&self.notify_tx),
            elicitation_tx: Arc::clone(&self.elicitation_tx),
            request_tracker: Arc::clone(&self.request_tracker),
            service_id: self.request_tracker.next_service_id(),
            pooled: self.pooled,
            pool_runtime: self.pooled.then(tokio::runtime::Handle::current),
            event_source: self.event_source(),
            progress: Arc::clone(&self.progress),
            // rmcp numbers progress tokens per connection; a new generation keeps them unique across reconnects.
            progress_generation: self
                .progress_generations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }

    fn event_source(&self) -> Option<McpEventSource> {
        self.server_id.map(|server_id| McpEventSource {
            server_id,
            client_id: Some(self.client_id()),
        })
    }

    pub fn owned_event(&self, event: McpClientEvent) -> McpClientEvent {
        owned_event(self.event_source(), event)
    }

    /// Progress-token registry shared with this client's handler.
    pub fn progress_registry(&self) -> &Arc<crate::progress::ProgressRegistry> {
        &self.progress
    }

    /// Wire a sender for [`McpClientEvent`]s emitted by this client.
    ///
    /// Mutates the shared slot synchronously.
    /// The [`FuigoClientHandler`] handed to `client.serve` and the [`crate::liveness::spawn_transport_liveness`] task read through the same Arc.
    /// So the change is observed session-wide on the next event.
    pub fn set_event_tx(&self, tx: Option<tokio::sync::mpsc::UnboundedSender<McpClientEvent>>) {
        *self.notify_tx.lock() = tx;
    }

    pub fn set_elicitation_tx(&self, tx: Option<crate::elicitation::ElicitationInbox>) {
        *self.elicitation_tx.lock() = tx;
    }

    /// Whether an elicitation sender is wired (F2 A1: a client published from the tool cache gets it before its
    /// handshake).
    pub fn has_elicitation_tx(&self) -> bool {
        self.elicitation_tx.lock().is_some()
    }

    /// Hold the returned guard while sending this server a request that is not an agent tool call.
    pub fn begin_outbound_request(&self) -> crate::elicitation::OutboundRequest {
        crate::elicitation::OutboundRequest::new(&self.request_tracker)
    }

    /// Bridge one elicitation request from an MRTR `input_required` round to the HITL UI.
    /// Same inbox path as the server-initiated `elicitation/create` handler, so both protocol
    /// generations share the coordinator, wire format, and card rendering.
    pub(crate) async fn bridge_elicit(
        &self,
        params: rmcp::model::ElicitRequestParams,
        ask: crate::elicitation::AskGuard,
    ) -> rmcp::model::ElicitResult {
        crate::elicitation::bridge_elicit(&self.elicitation_tx, &self.server_name, params, ask)
            .await
    }

    /// Snapshot the current event sender, if any.
    ///
    /// Used by [`crate::liveness::spawn_transport_liveness`], which captures a `Sender` clone at spawn time.
    /// Also used by [`Self::ensure_initialized`]'s post-handshake emit.
    /// Synchronous because the shared slot is a `parking_lot::Mutex`.
    pub fn event_tx_clone(&self) -> Option<tokio::sync::mpsc::UnboundedSender<McpClientEvent>> {
        self.notify_tx.lock().clone()
    }

    /// Install or replace this client's transport-liveness handle.
    /// Dropping the previous handle (if any) cancels its task; the new handle starts polling on its own schedule.
    /// Pass `None` to stop watching without installing a new one.
    ///
    /// Synchronous: the slot is a `parking_lot::Mutex`.
    /// The poller task uses an `Arc` clone of this same mutex so it can clear the slot from inside the task before exiting.
    pub fn set_liveness_handle(&self, handle: Option<crate::liveness::TransportLivenessHandle>) {
        *self.liveness_handle.lock() = handle;
    }

    /// Start the per-client transport-liveness watcher.
    ///
    /// Idempotent and gated:
    /// - Returns `false` for in-process SDK ([`Self::is_acp`]) clients: the watcher's only output is `TransportClosed`.
    ///   The dispatcher can't recover that for ACP (not in `configs`), so it would evict the client.
    ///   ACP recovers lazily via [`Self::reset_transport`] instead. Gated here so no caller can forget it.
    /// - Returns `false` if there's no `notify_tx` wired (subagent snapshot or pre-dispatcher state); nothing to do.
    /// - Returns `false` if the client isn't `Ready`.
    ///   A poller spawned then would just exit silently on its first poll; skipping the spawn entirely is cheaper.
    /// - Returns `false` if a live handle is already installed.
    /// - Otherwise spawns the poller and stores the handle.
    ///
    /// **TOCTOU note**: the state check is performed before the liveness lock is acquired.
    /// A concurrent re-handshake could move the state to `Initializing` between the check and the spawn.
    /// This is benign: the poller's first tick observes the non-`Ready` state and exits silently without emitting.
    /// So the worst case under TOCTOU is "the poller starts and immediately stops"; it never produces a spurious `TransportClosed`.
    ///
    /// Lifecycle: when the watcher emits `TransportClosed` it clears the slot itself.
    /// The next `arm_liveness_watcher` call can install a fresh handle without a manual [`Self::set_liveness_handle`] reset.
    pub async fn arm_liveness_watcher(
        self: &Arc<Self>,
        poll_interval: std::time::Duration,
    ) -> bool {
        if self.is_acp() {
            return false;
        }
        let Some(event_tx) = self.event_tx_clone() else {
            return false;
        };
        if !matches!(self.state_kind().await, ClientStateKind::Ready) {
            return false;
        }
        let mut slot = self.liveness_handle.lock();
        if slot.is_some() {
            return false;
        }
        let handle = crate::liveness::spawn_transport_liveness(
            self.server_name.clone(),
            Arc::clone(self),
            poll_interval,
            event_tx,
            Arc::clone(&self.liveness_handle),
        );
        *slot = Some(handle);
        true
    }

    /// One reqwest-backed MCP HTTP client, cloneable so both handshake phases
    /// (probe and legacy) share its connection pool. A `headers_helper` runs here once per
    /// connection (`helper_headers` holds its outcome, success or failure, for the protocol-version fallback), so every
    /// connection and every recovery gets fresh headers; its value wins over a configured
    /// header of the same name.
    async fn build_http_client(
        config: &HttpConfig,
        server_name: &str,
        warn_budget: crate::mcp_http_client::WarnBudget,
        helper_headers: &mut Option<
            Result<Vec<(String, String)>, crate::headers_helper::HeadersHelperError>,
        >,
    ) -> Result<crate::mcp_http_client::McpHttpClient<reqwest::Client>, McpError> {
        let outcome = match (&config.headers_helper, helper_headers.as_ref()) {
            (None, _) => Ok(Vec::new()),
            (Some(_), Some(got)) => got.clone(),
            (Some(command), None) => {
                let got = crate::headers_helper::run(command, server_name, &config.url).await;
                *helper_headers = Some(got.clone());
                got
            }
        };
        let mut helper_headers = outcome?;
        // The agent-id header is decided by the spawn context only, never by a helper.
        helper_headers.retain(|(key, _)| !key.eq_ignore_ascii_case(GROK_AGENT_ID_HEADER));
        let mut headers = parse_config_headers(
            server_name,
            "transport",
            config
                .headers
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        );
        warn_cleartext_helper_headers(server_name, &config.url, !helper_headers.is_empty());
        insert_helper_headers(&mut headers, server_name, &helper_headers);
        apply_user_agent_policy(&mut headers, server_name, &config.url);
        // reqwest 0.13; the policy chokepoint is typed for 0.12 and cannot wrap this builder.
        #[allow(clippy::disallowed_methods)]
        let mut builder = with_extra_root_certificates(
            fuigo_extra_ca::proxy_gate!(reqwest::Client::builder())
                .default_headers(headers)
                .connect_timeout(HTTP_CONNECT_TIMEOUT),
        );
        if config.local_agent_endpoint {
            // A local app endpoint must never see its agent-id header travel
            // through a proxy or follow a redirect off the machine.
            builder = builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
        }
        if (config.bearer_token_file.is_some() || config.headers_helper.is_some())
            && is_loopback_http_url(&config.url)
        {
            // reqwest sends `http://127.0.0.1` through `HTTP_PROXY` like any other host unless `NO_PROXY` says
            // otherwise, which would carry the bearer token off this machine in clear text. A loopback server with a
            // token file or a headers helper bypasses every proxy. (A non-loopback server must be https for a token
            // file, so a proxy sees only a tunnel.)
            builder = builder.no_proxy();
        }
        // rmcp requires reqwest 0.13; the approved xai helper is typed for 0.12.
        #[allow(clippy::disallowed_methods)]
        let client = builder
            .build()
            .map_err(|e| McpError::ClientError(format!("Failed to build HTTP client: {e}")))?;
        Ok(
            crate::mcp_http_client::McpHttpClient::new(client, server_name, warn_budget)
                .with_bearer_token_file(config.bearer_token_file.clone()),
        )
    }

    /// Cheap, non-blocking liveness predicate.
    ///
    /// Inspects the current [`ClientState`] under the state mutex only.
    /// It MUST NOT call [`Self::ensure_initialized`] or any other path that can trigger a network round-trip.
    /// Going through `ensure_initialized` could block UI callers (e.g. an MCP status modal) for up to `startup_timeout_sec` on a dead stdio server.
    ///
    /// Semantics:
    /// - `Ready(service)` with an open transport is `true`.
    /// - `Ready(service)` whose receiver-side has been dropped (typically because the rmcp service loop terminated) is `false`.
    ///   rmcp 2.1 `Peer::is_transport_closed` reports `self.tx.is_closed()` at `service.rs:703-705`.
    ///   `RunningService` derefs to `Peer` at `service.rs:716-722`.
    /// - A server that starts on its first call (F2 A2) and may be started now is `true`: its tools are usable.
    /// - Any other variant (`Empty`, `Pending`, `Initializing`) is `false`.
    ///
    /// HTTP idle caveat: for [`StreamableHttpClientTransport`] the rmcp service loop only terminates on send failure or explicit shutdown.
    /// A long-idle HTTP server therefore keeps `is_transport_closed()` returning `false`, and this method continues to report `true`.
    /// That is the desired semantics; a liveness probe would belong in a separate watcher, not here.
    pub async fn is_healthy(&self) -> bool {
        let guard = self.state.lock().await;
        if self.is_retired() {
            return false;
        }
        match &*guard {
            ClientState::Ready { service, .. } => !service.is_transport_closed(),
            ClientState::Pending(PendingTransport::Deferred(recipe)) => {
                let recipe = Arc::clone(recipe);
                drop(guard);
                self.deferred_start_cooling().is_none()
                    && self.deferred_start_revoked(&recipe).await.is_none()
            }
            _ => false,
        }
    }

    /// Atomic classification for the liveness watcher.
    ///
    /// Reads `state` once and projects onto [`LivenessCheck`]:
    /// distinguishes "transport actually closed" (emit and exit) from "state moved out of `Ready`" (exit silently).
    /// The watcher depends on this distinction: a plain `is_healthy`-based predicate cannot tell the cases apart.
    /// It would false-fire `TransportClosed` on re-handshake transitions.
    pub async fn liveness_check(&self) -> LivenessCheck {
        let guard = self.state.lock().await;
        match &*guard {
            ClientState::Ready { service, .. } => {
                if service.is_transport_closed() {
                    LivenessCheck::TransportClosed
                } else {
                    LivenessCheck::Healthy
                }
            }
            _ => LivenessCheck::Transient,
        }
    }

    /// State-machine snapshot for diagnostics and downstream UI.
    ///
    /// Like [`Self::is_healthy`], this is a cheap state inspection (no handshake, no network I/O).
    /// Maps [`ClientState`] onto a `Copy` enum so callers can match without holding a reference to the inner [`McpService`] / [`PendingTransport`].
    pub async fn state_kind(&self) -> ClientStateKind {
        let guard = self.state.lock().await;
        match &*guard {
            ClientState::Empty => ClientStateKind::Empty,
            ClientState::Pending(_) => ClientStateKind::Pending,
            ClientState::Initializing => ClientStateKind::Initializing,
            ClientState::Ready { .. } => ClientStateKind::Ready,
        }
    }

    /// Write this server's tool descriptors as JSON files under `<server_dir>/tools/`.
    ///
    /// The model reads these before issuing an MCP tool call.
    /// Each tool becomes `<server_dir>/tools/<sanitized_tool_name>.json` with `{name, description, inputSchema}`.
    /// Resources are intentionally left out: this harness exposes only MCP tool calls.
    /// Resource descriptors would advertise MCP-resource tools the model can't use.
    ///
    /// Best-effort: errors writing individual descriptors are logged but don't abort the run.
    /// Returns the number of files written.
    pub async fn materialize_descriptors(
        &self,
        server_dir: &std::path::Path,
    ) -> Result<usize, McpError> {
        let mcp_service = self.ensure_initialized().await?;

        // Collect descriptors via the async MCP API, then defer all filesystem work to a single `spawn_blocking`
        // The executor is then never blocked on `std::fs` (this runs on every MCP tool-set change, not just startup)
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut pages = 0usize;
        let mut seen_cursors = std::collections::HashSet::new();
        loop {
            let result = mcp_service
                .list_tools(Some(
                    PaginatedRequestParams::default().with_cursor(cursor.clone()),
                ))
                .await?;
            pages += 1;
            for tool in result
                .tools
                .into_iter()
                .take(MAX_TOOLS_PER_SERVER.saturating_sub(files.len()))
            {
                let descriptor = serde_json::json!({
                    "name": tool.name.as_ref(),
                    "description": tool.description.as_deref(),
                    "inputSchema": tool.input_schema.as_ref(),
                });
                match serde_json::to_vec_pretty(&descriptor) {
                    Ok(bytes) => files.push((
                        format!("{}.json", sanitize_descriptor_segment(tool.name.as_ref())),
                        bytes,
                    )),
                    Err(e) => tracing::warn!(
                        tool = %tool.name.as_ref(),
                        error = %e,
                        "failed to serialize MCP tool descriptor",
                    ),
                }
            }
            match result.next_cursor {
                Some(next) => {
                    if let Some(reason) =
                        tool_list_stop_reason(pages, files.len(), &next, &mut seen_cursors)
                    {
                        tracing::warn!(
                            server = %self.server_name,
                            pages,
                            tools = files.len(),
                            "MCP tools/list pagination stopped early ({reason}); remaining tools are ignored",
                        );
                        break;
                    }
                    cursor = Some(next);
                }
                None => break,
            }
        }

        // Write each descriptor atomically (temp file + rename) so a concurrent reader never sees a half-written JSON
        // Overlapping writers converge without a lock
        let tools_dir = server_dir.join("tools");
        tokio::task::spawn_blocking(move || -> Result<usize, McpError> {
            std::fs::create_dir_all(&tools_dir).map_err(|e| {
                McpError::ClientError(format!(
                    "failed to create MCP tools descriptor dir {}: {e}",
                    tools_dir.display()
                ))
            })?;
            let mut written = 0usize;
            for (file_name, bytes) in files {
                let path = tools_dir.join(&file_name);
                let write_result =
                    // at-rest: outside-roots the MCP descriptor root (workspace_mcps_root), never under sessions/ or logs/
                    tempfile::NamedTempFile::new_in(&tools_dir).and_then(|mut tmp| {
                        std::io::Write::write_all(&mut tmp, &bytes)?;
                        tmp.persist(&path).map_err(|e| e.error)
                    });
                match write_result {
                    Ok(_) => written += 1,
                    Err(e) => tracing::warn!(
                        path = %path.display(),
                        error = %e,
                        "failed to write MCP tool descriptor",
                    ),
                }
            }
            Ok(written)
        })
        .await
        .map_err(|e| McpError::ClientError(format!("descriptor write task panicked: {e}")))?
    }

    /// Read the server's `instructions` from the MCP initialize handshake.
    /// Before Ready, the instructions from its tool-cache entry (F2 A1), else `None`.
    pub async fn server_instructions(&self) -> Option<String> {
        let guard = self.state.lock().await;
        if let ClientState::Ready { service, .. } = &*guard {
            service
                .peer_info()?
                .instructions
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
        } else {
            self.cached_instructions
                .lock()
                .clone()
                .filter(|s| !s.trim().is_empty())
        }
    }

    /// F2 A1: set the instructions [`Self::server_instructions`] returns until the handshake finishes.
    pub fn set_cached_instructions(&self, instructions: Option<String>) {
        *self.cached_instructions.lock() = instructions;
    }

    /// F2 A1: the live `instructions` only (no cache fallback), for writing the tool cache.
    pub async fn live_instructions(&self) -> Option<String> {
        let guard = self.state.lock().await;
        if let ClientState::Ready { service, .. } = &*guard {
            service.peer_info()?.instructions.clone()
        } else {
            None
        }
    }

    // Server icons stay on peer_info (handshake) and are re-read here
    // Tool icons are snapshotted into McpState at registration because tools/list is not re-fetched for every status build
    pub async fn server_icons(&self) -> Vec<McpIcon> {
        let guard = self.state.lock().await;
        match &*guard {
            ClientState::Ready { service, .. } => service
                .peer_info()
                .and_then(|info| info.server_info.clone())
                .map(|server_info| McpIcon::from_rmcp_list(server_info.icons))
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// The handshake plus the first `tools/list`, bounded so a server that connects and then stalls
    /// cannot hold a caller indefinitely.
    ///
    /// The bound lives HERE, not in the callers. `ensure_initialized` bounds each handshake phase,
    /// but the post-handshake `tools/list` round-trip is otherwise unbounded, and a server that
    /// connects and then stalls on it would block `mcp_initialized` forever — hanging the pager's
    /// "Connecting MCPs (N/M)…" spinner. A caller cannot size this window from
    /// `startup_timeout_sec` alone: only the client knows whether the probe phase, the
    /// protocol-version fallback and an OAuth refresh retry are in play
    /// ([`Self::handshake_worst_case_secs`]).
    pub async fn get_tool_registrations(
        &self,
        mcp_state: Arc<Mutex<McpState>>,
    ) -> Result<Vec<McpToolRegistration>, McpError> {
        self.get_tools_and_registrations(mcp_state)
            .await
            .map(|(_, registrations)| registrations)
    }

    /// [`Self::get_tool_registrations`], plus the raw `tools/list` items they were built from (F2 A1: the tool cache
    /// stores and compares the raw list). Same bound.
    pub async fn get_tools_and_registrations(
        &self,
        mcp_state: Arc<Mutex<McpState>>,
    ) -> Result<(Vec<rmcp::model::Tool>, Vec<McpToolRegistration>), McpError> {
        // F2 A2: listing must not start a deferred server (init, bridge rebuild, subagents); only using it does.
        if let Some(tools) = &self.deferred_tools
            && self.is_deferred().await
        {
            let registrations = self
                .registrations_from_tools(tools.clone(), mcp_state)
                .await;
            return Ok((tools.clone(), registrations));
        }
        let list_window = self
            .startup_timeout_sec
            .max(Self::DISCOVER_PROBE_TIMEOUT_SECS);
        let budget = std::time::Duration::from_secs(
            self.handshake_worst_case_secs().saturating_add(list_window),
        );
        match tokio::time::timeout(budget, self.list_tool_registrations(mcp_state)).await {
            Ok(result) => result,
            Err(_) => Err(McpError::timeout(&self.server_name, budget)),
        }
    }

    async fn list_tool_registrations(
        &self,
        mcp_state: Arc<Mutex<McpState>>,
    ) -> Result<(Vec<rmcp::model::Tool>, Vec<McpToolRegistration>), McpError> {
        let tools = self.fetch_tools().await?;
        let registrations = self
            .registrations_from_tools(tools.clone(), mcp_state)
            .await;
        Ok((tools, registrations))
    }

    /// Handshake (if needed) and walk `tools/list`, bounded by page and tool caps.
    pub(crate) async fn fetch_tools(&self) -> Result<Vec<rmcp::model::Tool>, McpError> {
        self.fetch_tools_with(None).await
    }

    /// [`Self::fetch_tools`]; a pooled listing (`shared`) sends each page only while its counted call may still send
    /// (REVIEW-1 item 10: no page goes out once the generation drains).
    pub(crate) async fn fetch_tools_with(
        &self,
        shared: Option<(&crate::share_pool::ShareCall, tokio::time::Instant)>,
    ) -> Result<Vec<rmcp::model::Tool>, McpError> {
        let _ensure_init_timer = fuigo_telemetry::instrumentation::timer("mcp_ensure_initialized");
        let mcp_service = self.ensure_initialized().await?;

        let mut all_tools = Vec::new();
        let mut cursor: Option<String> = None;

        let _list_tools_timer = fuigo_telemetry::instrumentation::timer("mcp_list_tools");
        let mut pages = 0usize;
        let mut seen_cursors = std::collections::HashSet::new();
        loop {
            if let Some((call, deadline)) = shared
                && !call.can_send(deadline)
            {
                return Err(McpError::ClientError(
                    crate::share_types::ShareError::Closed.to_string(),
                ));
            }
            let list_tools_result = mcp_service
                .list_tools(Some(
                    PaginatedRequestParams::default().with_cursor(cursor.clone()),
                ))
                .await?;

            pages += 1;
            all_tools.extend(list_tools_result.tools);
            all_tools.truncate(MAX_TOOLS_PER_SERVER);

            match list_tools_result.next_cursor {
                Some(next) => {
                    if let Some(reason) =
                        tool_list_stop_reason(pages, all_tools.len(), &next, &mut seen_cursors)
                    {
                        tracing::warn!(
                            server = %self.server_name,
                            pages,
                            tools = all_tools.len(),
                            "MCP tools/list pagination stopped early ({reason}); remaining tools are ignored",
                        );
                        break;
                    }
                    cursor = Some(next);
                }
                None => break,
            }
        }
        Ok(all_tools)
    }

    /// Convert `tools/list` items into registrations through session admission. Live and cached (F2 A1) lists share
    /// this one conversion. Tools bind by server name, so a registration needs no live connection. It does not touch
    /// [`McpState::listed_tools`]: the caller records the list only when it accepts the registrations.
    pub async fn registrations_from_tools(
        &self,
        all_tools: Vec<rmcp::model::Tool>,
        mcp_state: Arc<Mutex<McpState>>,
    ) -> Vec<McpToolRegistration> {
        let event_writer = mcp_state.lock().await.event_writer().clone();
        let listed_count = all_tools.len();
        let registrations: Vec<_> = all_tools
            .into_iter()
            .filter_map(|tool| {
                let meta: Option<serde_json::Value> = tool
                    .meta
                    .as_ref()
                    .and_then(|m| serde_json::to_value(m).ok());

                let name = tool.name.to_string();
                let description = tool.description.map(|d| d.to_string()).unwrap_or_default();
                let mut schema = serde_json::to_value(tool.input_schema.as_ref())
                    .unwrap_or_else(|_| serde_json::json!({"type": "object"}));
                // Ensure the schema has "type": "object"
                // Some MCP servers (e.g., VSCode) send `inputSchema: {}` for tools with no parameters
                // Azure's OpenAI API rejects schemas without a `type` field with:
                // 'schema must be a JSON Schema of type: "object", got type: "None"'
                if let Some(obj) = schema.as_object_mut() {
                    obj.entry("type")
                        .or_insert_with(|| serde_json::json!("object"));
                    obj.entry("properties")
                        .or_insert_with(|| serde_json::json!({}));
                }

                let icons = McpIcon::from_rmcp_list(tool.icons);
                let mcp_tool = McpTool {
                    name: name.clone(),
                    description,
                    server_name: self.server_name.clone(),
                    mcp_state: Arc::clone(&mcp_state),
                    server_id: None,
                    schema,
                    meta,
                };
                match mcp_tool.into_registration() {
                    Ok(mut reg) => {
                        reg.icons = icons;
                        Some(reg)
                    }
                    Err(reason) => {
                        event_writer.emit(fuigo_session_events::Event::McpToolRegistrationFailed {
                            server_name: self.server_name.clone(),
                            tool_name: name,
                            error: reason.to_string(),
                        });
                        None
                    }
                }
            })
            .collect();
        if registrations.len() != listed_count {
            tracing::warn!(
                server = %self.server_name,
                listed = listed_count,
                admitted = registrations.len(),
                skipped = listed_count.saturating_sub(registrations.len()),
                "MCP tools/list included tools skipped by session admission"
            );
        }

        // Warn about tool_timeouts keys that don't match any discovered tool.
        // This catches typos like `creat_issue` instead of `create_issue`.
        if !self.tool_timeouts.is_empty() {
            // Registration names are qualified ("server__tool"); tool_timeouts keys are raw tool names
            // Strip the server prefix for comparison
            let prefix = format!("{}{}", self.server_name, MCP_TOOL_NAME_DELIMITER);
            let raw_names: Vec<&str> = registrations
                .iter()
                .map(|r| r.name.strip_prefix(prefix.as_str()).unwrap_or(&r.name))
                .collect();
            let discovered: std::collections::HashSet<&str> = raw_names.iter().copied().collect();
            for key in self.tool_timeouts.keys() {
                if !discovered.contains(key.as_str()) {
                    tracing::info!(
                        server = %self.server_name,
                        tool_timeout_key = %key,
                        "tool_timeouts entry '{}' does not match any tool exposed by MCP server '{}' \
                         (available: {}). The per-tool timeout will have no effect — check for typos.",
                        key,
                        self.server_name,
                        raw_names.join(", "),
                    );
                }
            }
        }

        registrations
    }

    pub async fn read_resource_for_call(
        &self,
        uri: &str,
        shared: Option<&crate::share_pool::ShareCall>,
    ) -> Result<rmcp::model::ReadResourceResult, String> {
        let service = self
            .service_for_call()
            .await
            .map_err(|error| format!("{MCP_CALL_NOT_SENT}: {error}"))?;
        if self.is_retired() || service.is_transport_closed() {
            return Err(MCP_CALL_NOT_SENT.into());
        }
        if let Some(call) = shared {
            call.delivery().mark_sent();
        }
        tokio::select! {
            biased;
            result = service.read_resource(rmcp::model::ReadResourceRequestParams::new(uri)) => {
                match result {
                    Err(error) if is_retriable_transport_error(&error) && !request_never_executed(&error) => {
                        Err(MCP_CALL_RESULT_UNKNOWN.into())
                    }
                    result => result.map_err(|error| format!("resource read failed: {error}")),
                }
            }
            _ = self.retired() => Err(MCP_CALL_RESULT_UNKNOWN.into()),
        }
    }

    /// Call a tool directly on the MCP server (for testing/debugging).
    pub async fn call_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        self.call_tool_with_delivery(tool_name, arguments, &CallDelivery::default())
            .await
    }

    pub async fn call_tool_with_delivery(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
        delivery: &CallDelivery,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        self.call_legacy_tool(tool_name, arguments, None, delivery)
            .await
    }

    pub(crate) async fn call_legacy_tool(
        &self,
        tool_name: &str,
        arguments: serde_json::Value,
        shared: Option<(&crate::share_pool::ShareCall, tokio::time::Instant)>,
        delivery: &CallDelivery,
    ) -> Result<rmcp::model::CallToolResult, McpError> {
        if self.pooled && shared.is_none() {
            return Err(McpError::ClientError(MCP_CALL_NOT_SENT.into()));
        }
        let _request = self.begin_outbound_request();
        let mcp_service = self.service_for_call().await.map_err(|error| {
            if self.is_retired() {
                McpError::ClientError(MCP_CALL_NOT_SENT.into())
            } else {
                error
            }
        })?;
        let mut params = CallToolRequestParams::new(tool_name.to_string());
        params.arguments = arguments.as_object().cloned();
        stamp_prompt_scope(&mut params);
        let send = send_tool_call(&mcp_service, params, None, Some(self), shared, |_| {
            delivery.mark_sent();
        });
        tokio::select! {
            biased;
            result = send => match result {
                Ok(rmcp::model::CallToolResponse::Complete(result)) => Ok(result),
                Ok(_) if self.pooled => Err(McpError::ClientError(
                    "Shared servers cannot request input".into(),
                )),
                Ok(_) => Err(McpError::ClientError("Expected a complete tool response".into())),
                Err(error) if matches!(error, ServiceError::UnexpectedResponse)
                    || (is_retriable_transport_error(&error) && !request_never_executed(&error)) =>
                {
                    Err(McpError::ClientError(delivery.lost_message().into()))
                }
                Err(error) => Err(error.into()),
            },
            _ = self.retired() => Err(McpError::ClientError(delivery.lost_message().into())),
        }
    }
}

/// Prompt scope (1.0.48, design A7): an outgoing `tools/call` carries `params._meta.{promptId, originPromptId}` of the work
/// that made the call (bound on the calling task); a call outside any prompt is left as it was.
pub fn stamp_prompt_scope(params: &mut CallToolRequestParams) {
    let mut meta = serde_json::Map::new();
    fuigo_acp_lib::prompt_scope::stamp_if_bound(&mut meta);
    if !meta.is_empty() {
        let object = params
            .meta
            .get_or_insert_with(rmcp::model::RequestMetaObject::new);
        for (key, value) in meta {
            object.0.0.entry(key).or_insert(value);
        }
    }
}

fn contains_session_placeholder(value: &str) -> bool {
    value.contains("{{session_id}}") || value.contains("${session_id}")
}

/// Sanitize an MCP server name into a safe filename component.
fn sanitize_mcp_log_filename(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .take(96)
        .map(|c| match c {
            c if c.is_ascii_alphanumeric() => c,
            '.' | '_' | '-' => c,
            _ => '_',
        })
        .collect();
    if sanitized.is_empty() {
        "server".into()
    } else {
        sanitized
    }
}

/// Copy an MCP server's stderr to `~/.fuigo/logs/mcp/<server>.stderr.log`
/// in a background task. Truncated per spawn.
fn drain_mcp_stderr_to_log(server_name: &str, mut stderr: tokio::process::ChildStderr) {
    // Without a log the pipe is still read to the end: a dropped pipe would fail the server's next stderr write.
    let discard = |mut stderr: tokio::process::ChildStderr| {
        tokio::spawn(async move {
            // at-rest: outside-roots discarded into a sink, nothing is stored
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });
    };
    let log_dir = fuigo_config::logs_dir().join("mcp");
    if let Err(e) = std::fs::create_dir_all(&log_dir) {
        tracing::warn!("MCP stderr drain: failed to create log dir: {e}");
        discard(stderr);
        return;
    }
    let log_path = log_dir.join(format!(
        "{}.stderr.log",
        sanitize_mcp_log_filename(server_name)
    ));

    let file = match std::fs::OpenOptions::new()
        .create(true)
        // at-rest: opened only for the AtRestStream copy below
        .write(true)
        .truncate(true)
        .open(&log_path)
    {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(
                "MCP stderr drain: failed to open {}: {e}",
                log_path.display()
            );
            discard(stderr);
            return;
        }
    };
    let mut file = tokio::fs::File::from_std(file);
    let server_name = server_name.to_string();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        // S2 (design §2.5): stderr goes through the at-rest stream; EOF or an error releases what it holds back.
        let mut stream = fuigo_secrets::at_rest::AtRestStream::new();
        let (mut buf, mut out) = (vec![0u8; 8192], Vec::new());
        let copied: std::io::Result<()> = async {
            loop {
                let n = stderr.read(&mut buf).await?;
                if n == 0 {
                    return Ok(());
                }
                out.clear();
                stream.push(&buf[..n], &mut out);
                file.write_all(&out).await?;
            }
        }
        .await;
        out.clear();
        stream.finish(&mut out);
        let finished = async {
            file.write_all(&out).await?;
            file.flush().await
        }
        .await;
        if let Err(e) = copied.and(finished) {
            tracing::warn!("MCP stderr drain '{server_name}': {e}");
        }
    });
}

/// A server's HTTP headers as they are sent: the saved key bound where a header's CONFIGURED text names it, THEN the
/// session id substituted (P133). In this order the substituted text can never complete a reference: a session id is
/// client-chosen (a fork's `newSessionId`), and `Bearer ${${session_id}}` with the id `FUIGO_API_KEY` would otherwise
/// become `${FUIGO_API_KEY}` after the saved-key refusal had run, and be bound the key.
fn http_headers_for_server(
    mut headers: Vec<acp::HttpHeader>,
    session_id: Option<&str>,
    first_party_key: Option<&str>,
) -> Vec<(String, String)> {
    for header in headers.iter_mut() {
        if let std::borrow::Cow::Owned(resolved) =
            send_first_party_key_references(&header.value, first_party_key)
        {
            header.value = resolved;
        }
    }
    expand_session_id_headers(headers, session_id)
}

fn expand_session_id_headers(
    headers: Vec<acp::HttpHeader>,
    session_id: Option<&str>,
) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter_map(|header| {
            let value = header.value;
            if let Some(session_id) = session_id {
                let expanded = value
                    .replace("{{session_id}}", session_id)
                    .replace("${session_id}", session_id);
                Some((header.name, expanded))
            } else if contains_session_placeholder(&value) {
                None
            } else {
                Some((header.name, value))
            }
        })
        .collect()
}

/// Decide the actual (program, args) to spawn for a stdio MCP server.
///
/// On Windows, npm ships launchers like `npx`/`npm`/`pnpm`/`yarn` as `.cmd` batch shims (there is no `npx.exe`).
/// `CreateProcessW` only appends `.exe` and ignores `PATHEXT`, so `Command::new("npx")` fails with "file not found".
/// We resolve the bare name on `PATH` (honoring `PATHEXT`, via the `resolve` closure) so std spawns the real launcher path (e.g. `npx.cmd`).
/// std then runs `.cmd`/`.bat` through `cmd.exe` with hardened arg escaping.
/// On non-Windows we never touch the command. A command containing a path separator is used as-is.
/// The resolved path is returned as an `OsString` so it reaches `Command::new` without a lossy UTF-8 round-trip.
fn plan_stdio_spawn(
    command: &str,
    args: &[String],
    is_windows: bool,
    resolve: impl Fn(&str) -> Option<std::path::PathBuf>,
) -> (OsString, Vec<String>) {
    if is_windows
        && !command.contains('/')
        && !command.contains('\\')
        && let Some(resolved) = resolve(command)
    {
        return (resolved.into_os_string(), args.to_vec());
    }
    (OsString::from(command), args.to_vec())
}

fn is_figma_mcp(server_name: &str, url: &str) -> bool {
    if server_name.eq_ignore_ascii_case("figma") {
        return true;
    }
    // Legacy direct managed name (`fuigo_com_figma`); newer clients use gateway tools (`managed_mcp_gateway_tools_enabled`).
    const MANAGED_PREFIX: &str = "fuigo_com_";
    if let (Some(prefix), Some(rest)) = (
        server_name.get(..MANAGED_PREFIX.len()),
        server_name.get(MANAGED_PREFIX.len()..),
    ) && prefix.eq_ignore_ascii_case(MANAGED_PREFIX)
        && rest.eq_ignore_ascii_case("figma")
    {
        return true;
    }
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "figma.com" || h.ends_with(".figma.com"))
}

fn ensure_figma_user_agent(headers: &mut reqwest::header::HeaderMap, server_name: &str, url: &str) {
    if !is_figma_mcp(server_name, url) {
        return;
    }
    if headers.contains_key(reqwest::header::USER_AGENT) {
        return;
    }
    headers.insert(
        reqwest::header::USER_AGENT,
        reqwest::header::HeaderValue::from_static("fuigo-cli"),
    );
}

static DEFAULT_USER_AGENT: LazyLock<reqwest::header::HeaderValue> = LazyLock::new(|| {
    format!("fuigo-cli/{}", fuigo_version::VERSION)
        .parse()
        .unwrap_or_else(|_| reqwest::header::HeaderValue::from_static("fuigo-cli"))
});

fn ensure_default_user_agent(headers: &mut reqwest::header::HeaderMap) {
    if headers.contains_key(reqwest::header::USER_AGENT) {
        return;
    }
    headers.insert(reqwest::header::USER_AGENT, DEFAULT_USER_AGENT.clone());
}

/// Figma keeps its pinned bare `fuigo-cli` attribution token; every other server gets the versioned default.
/// A `User-Agent` already in the map always wins.
fn apply_user_agent_policy(headers: &mut reqwest::header::HeaderMap, server_name: &str, url: &str) {
    ensure_figma_user_agent(headers, server_name, url);
    ensure_default_user_agent(headers);
}

fn is_descriptive_header(name: &reqwest::header::HeaderName) -> bool {
    use reqwest::header::{
        ACCEPT, ACCEPT_ENCODING, ACCEPT_LANGUAGE, CACHE_CONTROL, CONNECTION, CONTENT_LENGTH,
        CONTENT_TYPE, USER_AGENT,
    };
    [
        ACCEPT,
        ACCEPT_ENCODING,
        ACCEPT_LANGUAGE,
        CACHE_CONTROL,
        CONNECTION,
        CONTENT_LENGTH,
        CONTENT_TYPE,
        USER_AGENT,
    ]
    .contains(name)
}

/// Convert configured header pairs to a `HeaderMap` for every MCP streamable-HTTP request path.
/// Invalid pairs are warned and skipped; for duplicate names the last valid value wins (`HeaderMap::insert`).
/// `stage` disambiguates the warning.
/// One bad configured pair is reported by both the anonymous probe and the transport build on a single connection attempt.
fn parse_config_headers<'a>(
    server_name: &str,
    stage: &'static str,
    pairs: impl Iterator<Item = (&'a str, &'a str)>,
) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    for (key, value) in pairs {
        match (
            reqwest::header::HeaderName::from_bytes(key.as_bytes()),
            value.parse::<reqwest::header::HeaderValue>(),
        ) {
            (Ok(name), Ok(val)) => {
                // A configured header value is a credential actually sent: record it, so a server
                // that echoes it back has it replaced at the display, log and telemetry sinks. Standard descriptive
                // headers are not credentials and would only rewrite ordinary words.
                if !is_descriptive_header(&name) {
                    fuigo_telemetry::sent_credentials::record_header_value(value);
                }
                headers.insert(name, val);
            }
            _ => {
                tracing::warn!(
                    server = server_name,
                    stage,
                    "Skipping invalid MCP HTTP header: {key}"
                );
            }
        }
    }
    headers
}

/// A helper's headers go to a remote `http://` URL in clear text: warn once per server, never refuse.
fn warn_cleartext_helper_headers(server_name: &str, url: &str, has_headers: bool) {
    static WARNED: LazyLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        LazyLock::new(Default::default);
    let cleartext =
        url::Url::parse(url).is_ok_and(|u| u.scheme() == "http") && !is_loopback_http_url(url);
    if has_headers && cleartext && WARNED.lock().insert(server_name.to_owned()) {
        tracing::warn!(
            server = server_name,
            "headers_helper headers are sent to a non-loopback http:// URL in clear text; use https"
        );
    }
}

/// Add a `headers_helper`'s pairs to `headers`; a helper value wins over a configured header of its name. The helper's
/// output is a credential, so a pair that is not a valid header is skipped with a count only, never its name or value
/// .
fn insert_helper_headers(
    headers: &mut reqwest::header::HeaderMap,
    server_name: &str,
    pairs: &[(String, String)],
) {
    let mut skipped = 0usize;
    for (key, value) in pairs {
        match (
            reqwest::header::HeaderName::from_bytes(key.as_bytes()),
            value.parse::<reqwest::header::HeaderValue>(),
        ) {
            (Ok(name), Ok(val)) => {
                if !is_descriptive_header(&name) {
                    fuigo_telemetry::sent_credentials::record_header_value(value);
                }
                headers.insert(name, val);
            }
            _ => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::warn!(
            server = server_name,
            skipped,
            "Skipping headers_helper output that is not a valid HTTP header"
        );
    }
}

/// The first-party key as config that names it sees it now (the saved key, or an exported one): one read per MCP
/// server construction.
fn first_party_key_snapshot() -> Option<String> {
    fuigo_config::resolve_credential_env_var(fuigo_config::FIRST_PARTY_KEY_ENV_VAR)
}

/// `text` with its first-party key references resolved from `first_party_key` (P70a late binding). When that hands
/// this server the key, the key is also recorded as a credential actually sent (P70b), so a server, gateway or proxy
/// that echoes it back has it replaced at the display and log sinks like any other sent credential. An escaped or
/// absent reference records nothing.
///
/// P113: the key is recorded whenever the text handed to the server holds it, not only when a reference
/// was resolved here: an exported `FUIGO_API_KEY` is expanded when the config is loaded, so the text arrives here
/// already holding the key.
fn send_first_party_key_references<'a>(
    text: &'a str,
    first_party_key: Option<&str>,
) -> std::borrow::Cow<'a, str> {
    let resolved = fuigo_config::read_first_party_key_references(text, first_party_key);
    if let Some(key) = first_party_key
        && resolved.contains(key)
    {
        fuigo_telemetry::sent_credentials::record(key);
    }
    resolved
}

fn stdio_path_override(env: &[acp::EnvVariable]) -> Option<&str> {
    env.iter()
        .find(|e| e.name.eq_ignore_ascii_case("PATH"))
        .map(|e| e.value.as_str())
}

/// The child's environment: the shell environment policy (which strips `FUIGO_API_KEY` by name), then the server's
/// configured `env`. P70a: a `${FUIGO_API_KEY}` / `$FUIGO_API_KEY` written in a value is resolved here, at spawn, with
/// `first_party_key` (the caller's one snapshot of the in-memory key store for this server, Astra f11), so the key
/// reaches this child only and no record of the config holds it.
fn apply_stdio_env(
    cmd: &mut Command,
    env: &[acp::EnvVariable],
    session_id: Option<&str>,
    first_party_key: Option<&str>,
) {
    fuigo_tools::util::apply_shell_environment_policy(cmd, None);
    for env_variable in env {
        cmd.env(
            &env_variable.name,
            send_first_party_key_references(&env_variable.value, first_party_key).as_ref(),
        );
    }
    if let Some(session_id) = session_id {
        cmd.env("FUIGO_SESSION_ID", session_id);
    }
}

/// `true` when `url` is an `http(s)` URL whose host is a loopback address
/// (`127.0.0.0/8`, `::1`) or `localhost`: a process on this machine.
pub(crate) fn is_loopback_http_url(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        Some(url::Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        None => false,
    }
}

/// The `bearer_token_file` a server's `_meta` names, checked for the things that do not need the file: the path is
/// absolute or `~/`-relative, the URL is `https` (or `http` to this machine), and no `Authorization` header is also
/// set. Any failure refuses THIS server only, with a reason that names the server and never any file content.
fn bearer_token_file_for_server(
    name: &str,
    url: &str,
    headers: &[(String, String)],
    meta: Option<&acp::Meta>,
) -> Result<Option<crate::bearer_token_file::BearerTokenFile>, McpError> {
    use crate::bearer_token_file::{BearerTokenFile, BearerTokenFileError, BearerTokenPath};
    let refuse = |reason: BearerTokenFileError| {
        McpError::ClientError(format!("MCP server '{name}': {reason}"))
    };
    let Some(configured) = crate::bearer_token_file::configured_from_meta(meta).map_err(refuse)?
    else {
        return Ok(None);
    };
    let path = BearerTokenPath::parse(
        &configured,
        fuigo_config::mcp_bearer_file::home_dir().as_deref(),
    )
    .map_err(refuse)?;
    crate::bearer_token_file::check_url_may_carry_token(url).map_err(refuse)?;
    if headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    {
        return Err(refuse(BearerTokenFileError::ConflictsWithAuthorization));
    }
    Ok(Some(BearerTokenFile::new(path)))
}

/// The `headers_helper` command a server's `_meta` names. Together with a `bearer_token_file` both would supply the
/// credential, so THIS server is refused (load refuses it too; an agent's inline definition reaches here directly).
fn headers_helper_for_server(
    name: &str,
    meta: Option<&acp::Meta>,
    has_bearer_token_file: bool,
) -> Result<Option<String>, McpError> {
    let refuse = |reason: String| McpError::ClientError(format!("MCP server '{name}': {reason}"));
    let Some(command) = crate::headers_helper::configured_from_meta(meta)
        .map_err(|reason| refuse(reason.to_string()))?
    else {
        return Ok(None);
    };
    if has_bearer_token_file {
        return Err(refuse(
            "headers_helper and bearer_token_file both supply the credential; set one".to_owned(),
        ));
    }
    Ok(Some(command))
}

/// Decide the agent-id header for one HTTP server and return whether it gets
/// the first-party local-agent posture (no OAuth probe, no proxy, no redirects).
///
/// A caller-supplied [`GROK_AGENT_ID_HEADER`] is always removed: a config must
/// not be able to impersonate a first-party endpoint. The header (carrying the
/// session id) is added only when the spawn context designates the server
/// first-party AND its URL is a loopback address. First-party status is decided
/// by configured server name upstream; the loopback requirement means a name
/// alone can never send the session id, or drop proxy/OAuth handling, for a
/// server off this machine (P91 R5).
fn apply_agent_id_header(
    headers: &mut Vec<(String, String)>,
    name: &str,
    url: &str,
    ctx: &McpSpawnCtx<'_>,
) -> Result<bool, McpError> {
    headers.retain(|(header, _)| !header.eq_ignore_ascii_case(GROK_AGENT_ID_HEADER));
    if !ctx.send_grok_agent_id_header {
        return Ok(false);
    }
    if !is_loopback_http_url(url) {
        tracing::warn!(
            server = %name,
            "MCP server is designated first-party but is not on a loopback address; \
             not sending {GROK_AGENT_ID_HEADER} and keeping the normal transport"
        );
        return Ok(false);
    }
    if let Some(session_id) = ctx.session_id {
        reqwest::header::HeaderValue::try_from(session_id).map_err(|error| {
            McpError::ClientError(format!("invalid {GROK_AGENT_ID_HEADER} value: {error}"))
        })?;
        headers.push((GROK_AGENT_ID_HEADER.to_owned(), session_id.to_owned()));
    }
    Ok(true)
}

/// Borrowed cross-cutting spawn context whose `scope`, when set, enrolls the stdio child for session-close reaping.
pub struct McpSpawnCtx<'a> {
    pub(crate) session_id: Option<&'a str>,
    pub(crate) event_writer: &'a fuigo_session_events::EventWriter,
    pub(crate) mode: OauthInteractivity,
    pub(crate) scope: Option<&'a ProcessScope>,
    pub(crate) discovery: McpOauthDiscovery,
    send_grok_agent_id_header: bool,
    /// See [`Self::with_deferred`].
    deferred: HashMap<McpServerName, Vec<rmcp::model::Tool>>,
    /// See [`Self::with_deferred_check`].
    deferred_check: Option<DeferredStartCheck>,
    server_scopes: HashMap<McpServerName, (Option<ProcessScope>, CancellationToken, u64)>,
}

impl<'a> McpSpawnCtx<'a> {
    pub fn for_session(
        session_id: &'a str,
        event_writer: &'a fuigo_session_events::EventWriter,
        mode: OauthInteractivity,
        scope: Option<&'a ProcessScope>,
    ) -> Self {
        Self {
            session_id: Some(session_id),
            event_writer,
            mode,
            scope,
            discovery: McpOauthDiscovery::Disk,
            send_grok_agent_id_header: false,
            deferred: HashMap::new(),
            deferred_check: None,
            server_scopes: HashMap::new(),
        }
    }

    pub fn with_grok_agent_id_header(mut self) -> Self {
        self.send_grok_agent_id_header = true;
        self
    }

    pub fn standalone(event_writer: &'a fuigo_session_events::EventWriter) -> Self {
        Self {
            session_id: None,
            event_writer,
            mode: OauthInteractivity::Interactive,
            scope: None,
            discovery: McpOauthDiscovery::Disk,
            send_grok_agent_id_header: false,
            deferred: HashMap::new(),
            deferred_check: None,
            server_scopes: HashMap::new(),
        }
    }

    /// F2 A2 (P-66): the stdio servers named here are not spawned now but on their first use; each comes with its
    /// sealed tool list. Every other start under this context stays eager.
    #[must_use]
    pub fn with_deferred(
        mut self,
        deferred: HashMap<McpServerName, Vec<rmcp::model::Tool>>,
    ) -> Self {
        self.deferred = deferred;
        self
    }

    pub fn with_server_scopes(
        mut self,
        state: &McpState,
        ids: &HashMap<McpServerName, u64>,
    ) -> Self {
        self.server_scopes = ids
            .iter()
            .map(|(name, id)| {
                let binding = state
                    .servers
                    .get(name)
                    .filter(|record| record.id == *id)
                    .map_or_else(
                        || {
                            let retired = CancellationToken::new();
                            retired.cancel();
                            (None, retired, *id)
                        },
                        |record| (record.scope.clone(), record.lifetime.clone(), record.id),
                    );
                (name.clone(), binding)
            })
            .collect();
        self
    }

    /// The live start check applies to eager and deferred stdio servers alike.
    #[must_use]
    pub fn with_deferred_check(mut self, check: DeferredStartCheck) -> Self {
        self.deferred_check = Some(check);
        self
    }

    #[must_use]
    pub fn with_oauth_discovery(mut self, discovery: McpOauthDiscovery) -> Self {
        self.discovery = discovery;
        self
    }
}

/// The file `command` names for a child with `env`, or `None` when it is not found.
fn which_stdio(command: &str, env: &[acp::EnvVariable]) -> Option<std::path::PathBuf> {
    if let Some(path) = stdio_path_override(env)
        && let Ok(cwd) = std::env::current_dir()
    {
        which::which_in(command, Some(path), cwd).ok()
    } else {
        which::which(command).ok()
    }
}

/// Inputs from the locally admitted raw table and the agent's applied launch context.
pub struct ShareLaunch {
    /// Raw, unexpanded user table. References are expanded once during preparation.
    pub server: acp::McpServerStdio,
    pub named_definition_digest: String,
    pub source: String,
    /// Host-wide revision of this launch source, checked by start_check against live consent.
    pub revision: crate::share_types::SourceRevision,
    pub trusted_cwd: std::path::PathBuf,
    pub account: Option<crate::share_types::ShareAccount>,
    pub sandbox: crate::share_types::ShareSandbox,
    pub environment_stable: bool,
    pub wire_diagnostics: bool,
    pub startup: std::time::Duration,
    /// The server's own tool timeouts and image setting, as a private client of it would get them. The startup
    /// budget is `startup`.
    pub client: McpClientTimeoutOverrides,
    pub start_check: DeferredStartCheck,
}

impl crate::share_pool::SharePool {
    /// Prepare without entering the reactor or consuming a private launch recipe.
    pub async fn prepare(
        &self,
        launch: ShareLaunch,
    ) -> Result<crate::share_types::Prepared, crate::share_types::PrivateReason> {
        self.prepare_with(launch, crate::share_key::share_key).await
    }

    #[doc(hidden)]
    pub async fn prepare_with(
        &self,
        launch: ShareLaunch,
        derive_key: fn(
            &[u8; 32],
            &crate::share_types::KeyInput<'_>,
        ) -> crate::share_types::ShareKey,
    ) -> Result<crate::share_types::Prepared, crate::share_types::PrivateReason> {
        let salt = *self.salt();
        let prepared =
            tokio::task::spawn_blocking(move || prepare_pooled_stdio(launch, &salt, derive_key))
                .await
                .unwrap_or(Err(crate::share_types::PrivateReason::LaunchChanged))?;
        self.track(&prepared);
        Ok(prepared)
    }

    /// Prepare for a session. The pool assigns the source revision from what it has observed (`launch.revision` is
    /// ignored): a new launch for the source supersedes the running generation, a launch the source has moved past
    /// stays private.
    pub async fn prepare_current(
        &self,
        launch: ShareLaunch,
    ) -> Result<crate::share_types::Prepared, crate::share_types::PrivateReason> {
        let salt = *self.salt();
        let mut prepared = tokio::task::spawn_blocking(move || {
            prepare_pooled_stdio(launch, &salt, crate::share_key::share_key)
        })
        .await
        .unwrap_or(Err(crate::share_types::PrivateReason::LaunchChanged))?;
        prepared.revision = self.revise(prepared.source, prepared.key);
        self.track(&prepared);
        Ok(prepared)
    }
}

fn prepare_pooled_stdio(
    launch: ShareLaunch,
    salt: &[u8; 32],
    derive_key: fn(&[u8; 32], &crate::share_types::KeyInput<'_>) -> crate::share_types::ShareKey,
) -> Result<crate::share_types::Prepared, crate::share_types::PrivateReason> {
    use crate::share_types::{KeyInput, Prepared, PrivateReason};
    use fuigo_tools::sandbox_launch::child_env;

    if launch.wire_diagnostics {
        return Err(PrivateReason::WireDiagnostics);
    }
    if !launch.environment_stable {
        return Err(PrivateReason::Environment);
    }
    let account = launch
        .account
        .as_ref()
        .filter(|account| {
            let id = account.id.trim();
            !id.is_empty() && !id.eq_ignore_ascii_case("unknown") && !account.endpoint.is_empty()
        })
        .ok_or(PrivateReason::Account)?;
    // The key hashes the session folder and the child inherits the process folder: they must be one folder.
    let cwd = std::env::current_dir()
        .ok()
        .filter(|cwd| cwd == &launch.trusted_cwd)
        .ok_or(PrivateReason::Folder)?;
    let first_party_key = first_party_key_snapshot();
    let expand = |text: &str| {
        let has_session = |text: &str| {
            contains_session_placeholder(text)
                || [
                    "$FUIGO_SESSION_ID",
                    "${FUIGO_SESSION_ID",
                    "%FUIGO_SESSION_ID%",
                    "FUIGO_SESSION_ID=",
                ]
                .iter()
                .any(|needle| text.contains(needle))
        };
        if has_session(text) {
            return Err(PrivateReason::SessionId);
        }
        let expanded = fuigo_config::expand_env_vars_in_string(text);
        let value =
            fuigo_config::read_first_party_key_references(&expanded, first_party_key.as_deref());
        if has_session(&value) {
            return Err(PrivateReason::SessionId);
        }
        Ok(value.into_owned())
    };
    let args: Vec<_> = launch
        .server
        .args
        .iter()
        .map(|arg| expand(arg))
        .collect::<Result<_, _>>()?;
    let env = launch
        .server
        .env
        .iter()
        .map(|item| {
            if if cfg!(windows) {
                item.name.eq_ignore_ascii_case("FUIGO_SESSION_ID")
            } else {
                item.name == "FUIGO_SESSION_ID"
            } {
                return Err(PrivateReason::SessionId);
            }
            Ok((item.name.as_str(), expand(&item.value)?))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let configured = &launch.server.command;
    let bare = configured.file_name() == Some(configured.as_os_str());
    if !configured.is_absolute() && !bare {
        return Err(PrivateReason::Program);
    }
    let denylist = fuigo_secrets::child_env::credential_denylist_generation();
    let mut command = Command::new(configured);
    fuigo_tools::util::apply_shell_environment_policy(&mut command, None);
    command
        .envs(env.iter().map(|(name, value)| (*name, value)))
        .env_remove("FUIGO_SESSION_ID");
    let effective = child_env(&command, []);
    let path = effective
        .iter()
        .find(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case("PATH")
            } else {
                name == "PATH"
            }
        })
        .map(|(_, path)| path);
    let program = which::which_in(configured, path, &cwd)
        .ok()
        .filter(|path| path.is_absolute())
        .ok_or(PrivateReason::Program)?;
    let mut resolved = Command::new(program);
    for (name, value) in command.as_std().get_envs() {
        match value {
            Some(value) => {
                resolved.env(name, value);
            }
            None => {
                resolved.env_remove(name);
            }
        }
    }
    resolved.current_dir(&cwd).kill_on_drop(true).args(args);
    fuigo_tools::util::detach_command(&mut resolved);
    fuigo_sandbox::child_net::restrict_child_network(&mut resolved);
    let argv: Vec<OsString> = std::iter::once(resolved.as_std().get_program())
        .chain(resolved.as_std().get_args())
        .map(ToOwned::to_owned)
        .collect();
    let mut input = KeyInput {
        named_definition_digest: &launch.named_definition_digest,
        argv: &argv,
        env: &effective,
        cwd: &cwd,
        sandbox: &launch.sandbox,
        account,
    };
    let key = derive_key(salt, &input);
    input.named_definition_digest = &launch.source;
    input.argv = &[];
    input.env = &[];
    let source = derive_key(salt, &input);
    let sent_credential = first_party_key
        .as_ref()
        .filter(|key| {
            !key.is_empty()
                && (argv
                    .iter()
                    .any(|arg| arg.to_string_lossy().contains(key.as_str()))
                    || env.iter().any(|(_, value)| value.contains(key.as_str())))
        })
        .cloned();
    let check = launch.start_check;
    let env_check = Box::new(move |cmd: &Command| {
        child_env(cmd, []) == effective
            && first_party_key_snapshot() == first_party_key
            && std::env::current_dir().is_ok_and(|current| current == cwd)
    });
    Ok(Prepared {
        command: resolved,
        denylist,
        valid: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        key,
        revision: launch.revision,
        start_check: check,
        source,
        name: launch.server.name,
        startup: launch.startup,
        client: launch.client,
        env_check,
        sent_credential,
    })
}

pub(crate) async fn start_pooled_stdio(
    prepared: crate::share_types::Prepared,
    owner: ProcessScope,
    global: ProcessScope,
    events: tokio::sync::mpsc::UnboundedSender<McpClientEvent>,
    reaped: tokio::sync::oneshot::Sender<bool>,
    broken: tokio_util::sync::CancellationToken,
) -> Result<Arc<McpClient>, crate::share_types::ShareError> {
    use crate::share_types::ShareError;
    let crate::share_types::Prepared {
        mut command,
        denylist,
        valid,
        name,
        startup,
        client: overrides,
        env_check,
        start_check,
        sent_credential,
        ..
    } = prepared;
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let owner_for_spawn = owner.clone();
    let name_for_spawn = name.clone();
    let result = tokio::task::spawn_blocking(move || {
        if start_check(&name_for_spawn).is_some() || !env_check(&command) {
            return Err(ShareError::Stale);
        }
        let _gate = STDIO_STARTS.read();
        let fence = fuigo_secrets::child_env::credential_denylist_fence();
        if owner_for_spawn.is_closed()
            || !valid.load(std::sync::atomic::Ordering::Relaxed)
            || denylist != fuigo_secrets::child_env::credential_denylist_generation()
        {
            return Err(ShareError::Stale);
        }
        let mut group = ProcessGroup::new().map_err(|_| ShareError::Start)?;
        #[allow(
            clippy::disallowed_methods,
            reason = "register both owners before releasing the start gate"
        )]
        let child = command.spawn().map_err(|_| ShareError::Start)?;
        drop(fence);
        let group = group.attach(&child).ok().map(|_| Arc::new(group));
        let registered = group
            .as_ref()
            .is_some_and(|group| owner_for_spawn.register(group) && global.register(group));
        let guard = SpawnGuard::new(child, group);
        drop(_gate);
        if let Some(credential) = sent_credential.as_deref() {
            fuigo_telemetry::sent_credentials::record(credential);
        }
        Ok((guard, registered))
    })
    .await;
    let (guard, registered) = match result {
        Ok(Ok(started)) => started,
        Ok(Err(err)) => {
            let _ = reaped.send(true);
            return Err(err);
        }
        Err(_) => return Err(ShareError::Start),
    };
    let (mut child, process_group) = guard.disarm();
    let stdio = (child.stdin.take(), child.stdout.take());
    let (stdin, stdout) = match stdio {
        (Some(stdin), Some(stdout)) if registered => (stdin, stdout),
        _ => {
            let _ = reap_shared(&mut child, signal_shared_group(process_group), reaped).await;
            return Err(ShareError::Start);
        }
    };
    let mut transport = ResilientRwTransport::new(
        stdout,
        stdin,
        name.clone(),
        fuigo_session_events::EventWriter::noop(),
    );
    transport.shared_failure = Some(broken);
    transport.initialize_id = Some(serde_json::Value::Null);
    let mut client = McpClient::new_stdio(
        name,
        SafeTokioChildProcess {
            child: Some(child),
            owner,
            process_group,
            transport,
            share_reap: Some(reaped),
        },
        Some(&McpClientTimeoutOverrides {
            startup_timeout_sec: Some(startup.as_secs()),
            handshake_deadline_sec: None,
            ..overrides
        }),
        None,
    );
    client.pooled = true;
    client.set_event_tx(Some(events));
    Ok(Arc::new(client))
}

/// Spawn one private stdio server for an eager or deferred start.
async fn spawn_stdio(
    recipe: &StdioRecipe,
    startup_timeout: u64,
) -> Result<SafeTokioChildProcess, McpError> {
    let acp::McpServerStdio {
        name,
        command,
        args,
        env,
        ..
    } = &recipe.server;
    let command_str = recipe
        .program
        .as_ref()
        .unwrap_or(command)
        .to_string_lossy()
        .into_owned();
    let spawn_start = std::time::Instant::now();
    // Scoped to the sync spawn-planning prologue: the timer's
    // Chrome-mode span guard must not cross the spawn await below.
    let cmd = {
        let _stdio_spawn_timer = fuigo_telemetry::instrumentation::timer("mcp_stdio_spawn");
        // P70a: an explicit `${FUIGO_API_KEY}` in `args` (and, below, `env`) is resolved here, for this child
        // only, from ONE snapshot of the key store (a concurrent `setApiKey` cannot give one server two keys).
        let first_party_key = first_party_key_snapshot();
        let args: Vec<String> = args
            .iter()
            .map(|arg| {
                send_first_party_key_references(arg, first_party_key.as_deref()).into_owned()
            })
            .collect();
        let (program, spawn_args) =
            plan_stdio_spawn(&command_str, &args, cfg!(windows), |c| which_stdio(c, env));
        let mut cmd = Command::new(&program);
        cmd.kill_on_drop(true).args(&spawn_args);
        apply_stdio_env(
            &mut cmd,
            env,
            recipe.session_id.as_deref(),
            first_party_key.as_deref(),
        );
        fuigo_tools::util::detach_command(&mut cmd);
        fuigo_sandbox::child_net::restrict_child_network(&mut cmd);
        cmd
    };

    let (transport, stderr_handle) = SafeTokioChildProcess::spawn(
        cmd,
        recipe.scope.as_ref(),
        recipe.owner.clone(),
        recipe.check.clone(),
        name.clone(),
        recipe.event_writer.clone(),
    )
    .await
    .map_err(|e| {
        let error = McpError::SpawnFailed {
            server: name.clone(),
            source: e,
        };
        tracing::error!("{}", error.safe_detail());
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::McpServerFailed {
            server_name: name.clone(),
            error_type: fuigo_telemetry::events::McpErrorType::SpawnFailed,
            duration_ms: spawn_start.elapsed().as_millis() as u64,
            timeout_sec: startup_timeout,
        });
        error
    })?;

    tracing::debug!("MCP server '{}' spawned: PID={:?}", name, transport.id());

    if let Some(stderr) = stderr_handle {
        drain_mcp_stderr_to_log(name, stderr);
    }
    Ok(transport)
}

pub async fn start_mcp_server(
    mcp_server: acp::McpServer,
    overrides: Option<&McpClientTimeoutOverrides>,
    meta_config: Option<&McpServerMetaConfig>,
    byo_config: Option<&McpOAuthConfig>,
    ctx: &McpSpawnCtx<'_>,
) -> Result<McpClient, McpError> {
    let Some((_, lifetime, id)) = ctx.server_scopes.get(mcp_server_name(&mcp_server)) else {
        return start_mcp_server_inner(mcp_server, overrides, meta_config, byo_config, ctx).await;
    };
    let removed = McpError::ClientError(format!(
        "MCP server '{}' was removed or disabled",
        mcp_server_name(&mcp_server)
    ));
    tokio::select! {
        biased;
        _ = lifetime.cancelled() => Err(removed),
        result = start_mcp_server_inner(mcp_server, overrides, meta_config, byo_config, ctx) => {
            result.map(|mut client| {
                client.lifetime = lifetime.child_token();
                client.server_id = Some(*id);
                client
            })
        }
    }
}

async fn start_mcp_server_inner(
    mcp_server: acp::McpServer,
    overrides: Option<&McpClientTimeoutOverrides>,
    meta_config: Option<&McpServerMetaConfig>,
    byo_config: Option<&McpOAuthConfig>,
    ctx: &McpSpawnCtx<'_>,
) -> Result<McpClient, McpError> {
    // No whole-start timer here: `InstrumentationTimer` holds a
    // Chrome-mode span guard that must not cross an await (it is `!Send`
    // and tracing's span stack is per-thread), and this fn awaits on every
    // transport. Durations are carried by the per-transport telemetry
    // events instead.
    match mcp_server {
        acp::McpServer::Stdio(server) => {
            if let Some(mc) = meta_config {
                tracing::info!(server = %server.name, ?mc, "MCP stdio: meta config override");
            }

            let mut recipe = StdioRecipe {
                owner: ctx
                    .server_scopes
                    .get(&server.name)
                    .and_then(|(scope, _, _)| scope.clone())
                    .unwrap_or_default(),
                server,
                session_id: ctx.session_id.map(str::to_owned),
                event_writer: ctx.event_writer.clone(),
                scope: ctx.scope.cloned(),
                program: None,
                check: ctx.deferred_check.clone(),
            };
            if let Some(tools) = ctx.deferred.get(&recipe.server.name) {
                recipe.program =
                    which_stdio(&recipe.server.command.to_string_lossy(), &recipe.server.env);
                return Ok(McpClient::new_deferred(
                    recipe,
                    tools.clone(),
                    overrides,
                    meta_config,
                ));
            }
            let (startup_timeout, _, _) = McpClient::load_timeouts(overrides, meta_config);
            let transport = spawn_stdio(&recipe, startup_timeout).await?;
            Ok(McpClient::new_stdio(
                recipe.server.name,
                transport,
                overrides,
                meta_config,
            ))
        }
        acp::McpServer::Http(acp::McpServerHttp {
            name,
            url,
            headers,
            meta,
            ..
        })
        | acp::McpServer::Sse(acp::McpServerSse {
            name,
            url,
            headers,
            meta,
            ..
        }) => {
            // P70a: an explicit `${FUIGO_API_KEY}` in a header value is resolved here, for this server's requests
            // (and its anonymous OAuth probe) only; the configured value keeps the reference.
            // One snapshot of the key store for all of this server's headers (Astra f11).
            // The key, once sent, is recorded for P70b's scrub of echoed credentials.
            let mut headers = http_headers_for_server(
                headers,
                ctx.session_id,
                first_party_key_snapshot().as_deref(),
            );
            let local_agent_endpoint =
                apply_agent_id_header(&mut headers, name.as_str(), url.as_str(), ctx)?;
            let bearer_token_file =
                bearer_token_file_for_server(&name, &url, &headers, meta.as_ref())?;
            let headers_helper =
                headers_helper_for_server(&name, meta.as_ref(), bearer_token_file.is_some())?;
            let http_config = HttpConfig {
                url: url.clone(),
                headers,
                local_agent_endpoint,
                bearer_token_file,
                headers_helper,
            };

            let auth_decision = if http_config.has_authorization_header() {
                tracing::debug!(
                    server = %name,
                    "Skipping OAuth discovery: server already has Authorization header"
                );
                HttpAuthDecision::NoOauthSupport
            } else if http_config.local_agent_endpoint {
                // First-party app endpoints addressed by agent id are local
                // desktop processes that never speak OAuth; probing them
                // would only add latency.
                HttpAuthDecision::NoOauthSupport
            } else {
                match ctx.discovery {
                    McpOauthDiscovery::Disk => decide_http_auth_from_disk(&name, &url).await,
                    McpOauthDiscovery::Network => {
                        decide_http_auth_over_network(
                            &name,
                            &url,
                            &http_config.headers,
                            ctx,
                            OAUTH_DISCOVERY_TIMEOUT,
                        )
                        .await
                    }
                }
            };
            match auth_decision {
                HttpAuthDecision::ManagerReady { manager, observed } => {
                    Ok(McpClient::new_http_auth(
                        name.clone(),
                        http_config,
                        manager,
                        observed,
                        byo_config.cloned(),
                        overrides,
                        meta_config,
                    ))
                }
                HttpAuthDecision::NoOauthSupport => Ok(McpClient::new_http(
                    name.clone(),
                    http_config,
                    overrides,
                    meta_config,
                )),
                // Avoid starting an unauthenticated HTTP worker that fatals on server OAuth challenge.
                HttpAuthDecision::NeedsInteractiveLogin => Err(McpError::AuthRequired {
                    server: name.clone(),
                }),
                HttpAuthDecision::Unreachable => Err(McpError::Unreachable {
                    server: name.clone(),
                }),
            }
        }
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive]; reject unknown transports.
        other => Err(McpError::ClientError(format!(
            "unsupported MCP server transport: {other:?}"
        ))),
    }
}

/// Why OAuth sign-in is not available for `server_url`, for a user who asked to sign in (P151).
///
/// `None` when the server simply offers no OAuth (or its metadata now validates); otherwise a reason built from the
/// classified error, naming only origins: never a query string, a provider's error text or a credential.
pub async fn explain_missing_oauth(server_url: &str) -> Option<String> {
    let Ok(manager) = crate::http_policy::auth_manager(server_url).await else {
        return Some(
            "its address is not allowed for OAuth sign-in by the network policy".to_string(),
        );
    };
    use rmcp::transport::auth::AuthError;
    let error = match crate::oauth::discover_metadata_bounded(&manager).await {
        Ok(_) | Err(AuthError::NoAuthorizationSupport) => return None,
        Err(error) => error,
    };
    tracing::warn!(url = %origin_of(server_url), "OAuth sign-in unavailable");
    Some(match &error {
        e if crate::oauth::metadata_unavailable(e) => format!(
            "its OAuth metadata could not be fetched from {}; try again later",
            origin_of(server_url)
        ),
        AuthError::AuthorizationServerMismatch {
            expected_issuer,
            received_issuer,
        } => format!(
            "its authorization server metadata was refused: it declares issuer {} where {} was expected (RFC 8414 requires them to match)",
            origin_of(received_issuer),
            origin_of(expected_issuer)
        ),
        AuthError::AuthorizationServerMissingIssuer { .. } => {
            "its authorization server metadata was refused: it does not declare its issuer".to_string()
        }
        AuthError::DiscoveryRequestFailed { .. } => {
            "its OAuth metadata discovery was refused (a redirect to another origin, too many redirects, or an address the network policy blocks)".to_string()
        }
        AuthError::ProtectedResourceMetadataInvalid { .. } => {
            "its protected resource metadata was refused: it names a different or invalid resource".to_string()
        }
        AuthError::MetadataError(message) if message.starts_with("OAuth metadata discovery failed for") => {
            "its OAuth metadata discovery was refused (a redirect to another origin, too many redirects, or an address the network policy blocks)".to_string()
        }
        AuthError::MetadataError(message) if message.contains("resource") => {
            "its protected resource metadata was refused: it names a different or invalid resource".to_string()
        }
        _ => "its OAuth metadata was refused as invalid; the details are in the Fuigo log".to_string(),
    })
}

/// The origin of a URL (`scheme://host:port`) for a client-visible message, or a placeholder.
fn origin_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .filter(|u| u.has_host())
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|| "an invalid address".to_string())
}

/// The client-visible reason for a failed sign-in. Only a refusal Fuigo recorded on the trusted side channel
/// ([`crate::http_policy::capture_trusted_refusal`]) is shown; the error text itself is never searched or echoed, since
/// it can carry a provider's error_description (r2). The details stay in the log.
fn client_safe_reason(raw: &str, trusted: Option<&str>) -> String {
    if let Some(refusal) = trusted {
        return bounded_reason(refusal);
    }
    if raw == crate::oauth::CONSENT_REFUSED {
        return crate::oauth::CONSENT_REFUSED.to_owned();
    }
    if raw.starts_with("OAuth consent timed out") {
        return "the sign-in in the browser was not completed in time; try again".to_string();
    }
    "the sign-in did not complete; the details are in the Fuigo log".to_string()
}

/// Keep a reason shown to a client to one readable line of bounded length.
fn bounded_reason(text: &str) -> String {
    const MAX: usize = 600;
    let flat = fuigo_tty_utils::scrub_unsafe_display(text, Some(' '));
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX {
        flat
    } else {
        format!("{}...", flat.chars().take(MAX).collect::<String>())
    }
}

/// Start every configured server concurrently (one future per server, no
/// cap); results are returned in input order.
pub async fn start_mcp_servers(
    mcp_servers: Vec<acp::McpServer>,
    overrides_map: &HashMap<String, McpClientTimeoutOverrides>,
    meta_config_map: &McpMetaConfigMap,
    oauth_config_map: &crate::oauth_config::McpOAuthConfigMap,
    ctx: &McpSpawnCtx<'_>,
) -> Vec<Result<McpClient, McpError>> {
    // No whole-batch timer: it would hold a Chrome-mode span guard across
    // the `join_all` await (see `start_mcp_server`).
    if !meta_config_map.is_empty() {
        tracing::info!(
            count = mcp_servers.len(),
            overrides = ?meta_config_map.keys().collect::<Vec<_>>(),
            "Starting MCP servers with meta config"
        );
    }

    // Uncapped on purpose (one future per server): the count is
    // config-bounded, the work is I/O-bound, and any cap is a slot to wait
    // on behind a stalled server.
    futures::future::join_all(mcp_servers.into_iter().map(|server| {
        let server_name = mcp_server_name(&server).to_owned();
        let overrides = overrides_map.get(&server_name);
        let mc = meta_config_map.get(&server_name);
        let byo = oauth_config_map.get(&server_name);
        async move { start_mcp_server(server, overrides, mc, byo, ctx).await }
    }))
    .await
}

/// Project a host-supplied MCP server name onto the tool-id charset.
///
/// A server name is the namespace half of every `server__tool` qualified name the model
/// sees, and a tool id admits only `[A-Za-z0-9_-]` per segment (see [`parse_mcp_qualified_name`]
/// and `fuigo_tool_protocol::ToolId`) - the rule the provider APIs impose on function names.
/// A host that keys connectors by reverse-DNS ids (`com.microsoft-playwright-mcp`) otherwise
/// loses every tool on that server to "Skipping MCP tool with invalid or ambiguous qualified name".
///
/// - every character outside `[A-Za-z0-9_-]` becomes `-`
/// - a run of two or more `_` collapses to one, so the single `__` boundary stays unambiguous
/// - leading and trailing `-` and `_` are trimmed (an edge `_` would fuse with the `__`
///   delimiter into `___`, which [`parse_mcp_qualified_name`] rejects as ambiguous); an empty
///   result becomes `mcp`
///
/// Identity for a name that is already well-formed, so hosts with clean names see no change.
pub fn sanitize_mcp_server_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut underscores = 0usize;
    for ch in raw.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '-' {
            ch
        } else if ch == '_' {
            '_'
        } else {
            '-'
        };
        if mapped == '_' {
            underscores += 1;
            if underscores > 1 {
                continue;
            }
        } else {
            underscores = 0;
        }
        out.push(mapped);
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '_');
    if trimmed.is_empty() {
        "mcp".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Replace the name inside an MCP server enum variant.
pub fn set_mcp_server_name(server: &mut acp::McpServer, name: String) {
    match server {
        acp::McpServer::Stdio(stdio) => stdio.name = name,
        acp::McpServer::Http(http) => http.name = name,
        acp::McpServer::Sse(sse) => sse.name = name,
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => {}
    }
}

/// Extract the name from an MCP server enum variant.
pub fn mcp_server_name(server: &acp::McpServer) -> &str {
    match server {
        acp::McpServer::Stdio(stdio) => &stdio.name,
        acp::McpServer::Http(http) => &http.name,
        acp::McpServer::Sse(sse) => &sse.name,
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => "unknown",
    }
}

pub fn mcp_transport_str(server: &acp::McpServer) -> &'static str {
    match server {
        acp::McpServer::Stdio(_) => "stdio",
        acp::McpServer::Http(_) => "http",
        acp::McpServer::Sse(_) => "sse",
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => "unknown",
    }
}

pub fn mcp_target_str(server: &acp::McpServer) -> String {
    match server {
        acp::McpServer::Stdio(acp::McpServerStdio { command, .. }) => command
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "stdio command".to_owned()),
        acp::McpServer::Http(acp::McpServerHttp { url, .. })
        | acp::McpServer::Sse(acp::McpServerSse { url, .. }) => origin_of(url),
        // TODO(acp-0.10): `McpServer` is #[non_exhaustive].
        _ => String::new(),
    }
}

impl McpClient {
    /// Minimal stub for unit tests in dependent crates.
    /// Hidden from rustdoc; not gated behind `#[cfg(test)]` so cross-crate test code can construct it without the host crate enabling a feature.
    #[doc(hidden)]
    pub fn stub(name: &str) -> Self {
        // Route through the single constructor (so new fields never need touching here), then downgrade to the no-transport placeholder
        // `Empty` state makes `ensure_initialized` error, and `reconnect = None` makes `reset_transport` return false
        // That is a client that can't reconnect, like a dead Stdio child
        // Overrides preserve the historical stub timeouts (10s startup / 60s tool)
        let overrides = McpClientTimeoutOverrides {
            startup_timeout_sec: Some(10),
            tool_timeout_sec: Some(60),
            ..Default::default()
        };
        let mut client = Self::new_with_transport(
            name.to_string(),
            PendingTransport::Http(HttpConfig {
                url: String::new(),
                headers: Vec::new(),
                local_agent_endpoint: false,
                bearer_token_file: None,
                headers_helper: None,
            }),
            Some(&overrides),
            None,
            None,
            None,
            None,
            None,
        );
        client.state = Arc::new(Mutex::new(ClientState::Empty));
        client.reconnect = None;
        client
    }
}

/// rmcp [`ClientHandler`] used by all MCP transports.
///
/// Routes server-pushed notifications through an [`tokio::sync::mpsc::UnboundedSender<McpClientEvent>`].
/// The session-actor dispatcher fans them out as ACP `fuigo/mcp/server_status` events.
///
/// ## RPIT, not `#[async_trait]`
///
/// rmcp 2.1's [`ClientHandler`] declares its async methods as return-position `impl Future`.
/// See `~/.cargo/registry/src/.../rmcp-2.1.0/src/handler/client.rs`, lines 202-217.
/// Applying `#[async_trait]` here would produce methods whose signature mismatches the trait, and the impl would not satisfy the bound.
/// The macro path is also unnecessary: the trait already supports `async fn` syntax indirectly via `impl Future<Output = ()> + Send + '_`.
///
/// Future contributor reading this: do **not** add `#[async_trait]`.
/// The methods below intentionally return `impl Future` directly.
///
/// ## Notification routing
///
/// `on_tool_list_changed` / `on_resource_list_changed` push an [`McpClientEvent`] into [`Self::notify_tx`].
/// If the receiver has been dropped (subagent teardown, session shutdown, or never wired; see [`McpClient::notify_tx`]), the send fails silently.
/// rmcp must not see an error from a notification handler or the service loop tears down.
#[derive(Debug)]
pub struct FuigoClientHandler {
    event_source: Option<McpEventSource>,
    /// Static `ClientConfig` returned by [`Self::get_info`]; built once at handshake time and stored to avoid re-allocating per call.
    info: ClientConfig,
    /// MCP server name this handler is bound to.
    /// Cloned into emitted events so the dispatcher can route per-server.
    server_name: McpServerName,
    /// **Shared** event sink: the same Arc lives on the owning [`McpClient`].
    /// Mutating the slot via [`McpClient::set_event_tx`] is observed here on the next read.
    /// So wiring the sender post-handshake works without restarting the rmcp service loop.
    notify_tx: SharedEventTx,
    elicitation_tx: crate::elicitation::SharedElicitationTx,
    request_tracker: Arc<crate::elicitation::RequestTracker>,
    service_id: crate::elicitation::ServiceId,
    pooled: bool,
    pool_runtime: Option<tokio::runtime::Handle>,
    /// Token -> owning tool call, for `notifications/progress`.
    progress: Arc<crate::progress::ProgressRegistry>,
    /// Which connection this handler serves; keys its progress tokens in the shared registry.
    progress_generation: crate::progress::Generation,
}

impl FuigoClientHandler {
    /// Which rmcp service of its client this handler serves; request ids restart with each one.
    pub(crate) fn service_id(&self) -> crate::elicitation::ServiceId {
        self.service_id
    }

    /// The connection generation this handler's progress tokens belong to.
    pub(crate) fn progress_generation(&self) -> crate::progress::Generation {
        self.progress_generation
    }

    /// Best-effort event emit.
    /// Reads the shared `notify_tx` slot on every call (so the handler picks up any post-handshake wiring done by [`McpClient::set_event_tx`]).
    /// Drops the send error: if the receiver is gone, the consumer has shut down and there's nothing useful to do here.
    /// Splitting this out keeps the trait methods short.
    fn emit(&self, ev: McpClientEvent) {
        let sender = self.notify_tx.lock().clone();
        if let Some(tx) = sender {
            let event = match ev {
                event @ (McpClientEvent::ToolsChanged { .. }
                | McpClientEvent::ResourcesChanged { .. }) => owned_event(self.event_source, event),
                event => event,
            };
            let _ = tx.send(event);
        }
    }
}

impl ClientHandler for FuigoClientHandler {
    // NOTE: `async fn` here is sugar for the trait's `-> impl Future<Output = ()> + Send + '_`
    // We INTENTIONALLY do not use `#[async_trait]`
    // rmcp 2.1's `ClientHandler` declares its notification methods as return-position `impl Future`
    // async_trait would produce a different (incompatible) signature.
    // See the [`FuigoClientHandler`] doc-comment for the full RPIT contract
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.emit(McpClientEvent::ToolsChanged {
            server: self.server_name.clone(),
        });
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.emit(McpClientEvent::ResourcesChanged {
            server: self.server_name.clone(),
        });
    }

    async fn on_progress(
        &self,
        params: rmcp::model::ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress.deliver(self.progress_generation, params);
    }

    async fn create_elicitation(
        &self,
        request: rmcp::model::ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<rmcp::model::ElicitResult, rmcp::ErrorData> {
        if self.pooled {
            return Ok(crate::elicitation::decline_result());
        }
        tracing::info!(
            server = %self.server_name,
            "MCP elicitation/create received"
        );
        // `context.ct` fires when the server cancels this request (`notifications/cancelled`)
        // Dropping the bridge future closes the job's response channel, which the shell coordinator observes to tear down the HITL card
        // Otherwise the popup would outlive the abandoned request and answer into the void
        let bridged = crate::elicitation::bridge_elicit(
            &self.elicitation_tx,
            &self.server_name,
            request,
            self.request_tracker.begin_server_ask(
                self.service_id,
                context
                    .extensions
                    .get::<rmcp::service::InboundStreamOrigin>(),
            ),
        );
        tokio::select! {
            result = bridged => Ok(result),
            _ = context.ct.cancelled() => {
                tracing::info!(
                    server = %self.server_name,
                    "elicitation/create cancelled by server; abandoning HITL bridge"
                );
                Ok(crate::elicitation::cancel_result())
            }
        }
    }

    // rmcp 3.x dropped the typed URL-elicitation completion handler; the
    // notification (either the 2026-07-28 `notifications/elicitation/response`
    // or the 2025-11-25 `notifications/elicitation/complete` spelling) now
    // arrives through the custom-notification catch-all.
    async fn on_custom_notification(
        &self,
        notification: rmcp::model::CustomNotification,
        _context: NotificationContext<RoleClient>,
    ) {
        if self.pooled {
            return;
        }
        if notification.method != "notifications/elicitation/response"
            && notification.method != "notifications/elicitation/complete"
        {
            tracing::debug!(
                server = %self.server_name,
                method = %notification.method,
                "ignoring unknown MCP notification"
            );
            return;
        }
        let Some(elicitation_id) = notification
            .params
            .as_ref()
            .and_then(|p| p.get("elicitationId"))
            .and_then(|v| v.as_str())
        else {
            tracing::warn!(
                server = %self.server_name,
                method = %notification.method,
                "elicitation completion notification without elicitationId; dropping"
            );
            return;
        };
        if !fuigo_tools::mcp_elicitation::chars_within(
            elicitation_id,
            fuigo_tools::mcp_elicitation::MAX_ELICIT_ID_CHARS,
        ) {
            tracing::warn!(
                server = %self.server_name,
                "oversized elicitation_id on complete; dropping"
            );
            return;
        }
        self.emit(McpClientEvent::ElicitationComplete {
            server: self.server_name.clone(),
            elicitation_id: elicitation_id.to_string(),
        });
    }

    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }
}

#[cfg(test)]
#[path = "servers_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "servers_p133_tests.rs"]
mod p133_tests;

#[cfg(test)]
#[path = "servers_p91_tests.rs"]
mod p91_tests;

#[cfg(test)]
#[path = "servers_p31_progress_tests.rs"]
mod p31_progress_tests;

#[cfg(test)]
#[path = "servers_p194_tests.rs"]
mod p194_tests;

#[cfg(test)]
#[path = "servers_p181_tests.rs"]
mod p181_tests;

#[cfg(all(test, unix))]
#[path = "servers_bearer_file_tests.rs"]
mod bearer_file_tests;

#[cfg(all(test, unix))]
#[path = "servers_headers_helper_tests.rs"]
mod headers_helper_tests;
