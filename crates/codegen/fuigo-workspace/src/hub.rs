//! Server integration for the workspace, over a single [`ToolServer`] connection.
//!
//! **Provider direction:** The workspace exposes its session tools to the server via [`ToolServer`] and [`WorkspaceToolHandler`].
//! When the server receives a `tool_call_request` it routes to the workspace's handler.
//! The handler dispatches to the workspace session matching the `session_id`.
//! Sessions are created on demand via `session.bind`; there is no privileged "main" session.
//!
//! **Session multiplexing:** Multiple sessions can be bound to the same workspace server concurrently.
//! Each gets its own workspace session (isolated CWD, shell state, toolset).
//! Sessions are created when the server sends a `session.bind` notification, and cleaned up on disconnect or explicit unbind.
//!
//! **Notifications:** The same `ToolServer` connection is used for subscribing to notifications (tool changes).
//! It also sends workspace events / tool notifications back to the server.
//!
//! The [`HubConnectionPool`] and auth credential are shared, so everything multiplexes over one WebSocket per `(url, principal)`.
//!
//! # Security considerations
//!
//! - **Provider direction** returns full `result.prompt_text` to the remote server.
//!   This may contain sensitive workspace data (file contents, env vars).
//!   Callers must ensure the server endpoint is trusted.
//! - **Consumer direction** remote tools are merged with `kind: None` and are only visible under `CapabilityMode::All`.
//!   They are dropped in subagent sessions with restricted capability modes.
use crate::error::{WorkspaceError, WorkspaceResult};
use crate::handle::WorkspaceHandle;
use async_trait::async_trait;
use fuigo_computer_hub_sdk::{
    AuthProvider, CLOSE_CODE_SANDBOX_TERMINATED, ClientError, HubConnectionPool, ToolServer,
    ToolServerBuilder, ToolServerHandler,
};
use fuigo_diag_server::DiagHandle;
use fuigo_tool_protocol::ToolId;
use fuigo_tool_runtime::{
    ToolCallContext, ToolError, ToolErrorKind, ToolStream, ToolStreamItem, TypedToolOutput,
    terminal_only,
};
use fuigo_tool_types::ToolDescription;
use fuigo_tools::registry::types::ToolConfig;
use serde_json::Value;
use std::sync::Arc;
use tokio::task::JoinHandle;
use url::Url;
/// Configuration for connecting to a server instance.
///
/// Passed via [`WorkspaceConfig::hub_config`](crate::config::WorkspaceConfig::hub_config).
/// When `Some`, the workspace can connect after construction via [`WorkspaceHandle::connect_hub`](crate::handle::WorkspaceHandle::connect_hub).
#[derive(Clone)]
pub struct HubConfig {
    /// Server WebSocket URL (`ws://` or `wss://`).
    pub url: Url,
    pub auth: Arc<dyn AuthProvider>,
    /// Activity tracker to poke on reconnect so the status publisher sends an immediate heartbeat (prevents status reverting to null).
    pub activity_tracker: Option<Arc<crate::activity::ActivityTracker>>,
    /// Stable server ID for `register_server` / `servers.list` / `server.bind`.
    /// When `None`, the SDK default (`"workspace-server"`) is used.
    /// Set to the sandbox `session_id` in production so each workspace server has a unique, predictable identity.
    pub server_id: Option<String>,
    /// Optional extra access key attached on the server connection when the non-production feature set is enabled.
    /// `None` on prod / local-dev.
    pub alpha_test_key: Option<String>,
    /// Permit a plaintext `ws://` server on a non-loopback host (mesh-secured).
    pub allow_insecure_ws: bool,
    /// Diagnostics-server state handle that drives the `/ready` state from connection events.
    /// `None` means no diagnostics server (embedded/local use).
    pub diag: Option<DiagHandle>,
}
impl std::fmt::Debug for HubConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubConfig")
            .field("url", &self.url.as_str())
            .field("auth", &"<redacted>")
            .field("server_id", &self.server_id)
            .finish()
    }
}
/// Live handle to a server connection, tool server, and notification listener.
///
/// Stored on [`WorkspaceShared`](crate::session::WorkspaceShared) as `Option<HubHandle>`.
/// Created by [`WorkspaceHandle::connect_hub`](crate::handle::WorkspaceHandle::connect_hub).
pub(crate) struct HubHandle {
    /// The tool server exposing workspace tools to the server (provider direction).
    /// Also used for subscribing to and sending notifications.
    pub(crate) server: ToolServer,
    /// Kept alive so the underlying WebSocket connection is not dropped.
    /// Dropping this last reference tears down the connection.
    #[allow(dead_code)]
    pub(crate) pool: Arc<HubConnectionPool>,
    /// Background tool server run loop task handle.
    server_task: Option<JoinHandle<()>>,
    /// Background notification listener task handle.
    notification_task: Option<JoinHandle<()>>,
    /// Background task that forwards `WorkspaceEvent`s as `tool.notify` custom frames through the server.
    event_publisher_task: Option<JoinHandle<()>>,
    /// Background drain feeding the `ActivityTracker` from the session tool-notification stream (see `run_activity_feed`).
    activity_feed_task: Option<JoinHandle<()>>,
    /// Background task that publishes `tool_server.status` to the server.
    status_publisher_task: Option<JoinHandle<()>>,
    /// Background task that listens for `session.bind` and creates workspace sessions.
    session_bind_task: Option<JoinHandle<()>>,
    /// Background codebase-index event forwarder.
    /// Tracked so shutdown aborts it (it holds the `events` sender and cannot self-terminate).
    codebase_index_forwarder_task: Option<JoinHandle<()>>,
    /// Background client ext-notification forwarder.
    client_ext_forwarder_task: Option<JoinHandle<()>>,
    /// Background tool-definitions event forwarder.
    /// Tracked so shutdown aborts it; otherwise a reconnect would stack a second subscriber processing every workspace event.
    tool_defs_forwarder_task: Option<JoinHandle<()>>,
}
impl std::fmt::Debug for HubHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HubHandle")
            .field("server", &self.server)
            .field(
                "server_task",
                if self.server_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .field(
                "notification_task",
                if self.notification_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .field(
                "event_publisher_task",
                if self.event_publisher_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .field(
                "activity_feed_task",
                if self.activity_feed_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .field(
                "status_publisher_task",
                if self.status_publisher_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .field(
                "session_bind_task",
                if self.session_bind_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .field(
                "codebase_index_forwarder_task",
                if self.codebase_index_forwarder_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .field(
                "client_ext_forwarder_task",
                if self.client_ext_forwarder_task.is_some() {
                    &"Some(<running>)"
                } else {
                    &"None"
                },
            )
            .finish()
    }
}
/// WS timing knobs forwarded from [`crate::StatusConfig`] into the SDK builder.
#[derive(Clone)]
pub(crate) struct HubWsTiming {
    pub ping: std::time::Duration,
    pub reconnect_backoff: Option<Vec<std::time::Duration>>,
    pub liveness_deadline: Option<std::time::Duration>,
}
impl HubWsTiming {
    pub(crate) fn from_status(cfg: &crate::StatusConfig) -> Self {
        Self {
            ping: cfg.ws_ping,
            reconnect_backoff: cfg.ws_reconnect_backoff.clone(),
            liveness_deadline: cfg.ws_liveness_deadline,
        }
    }
}
impl HubHandle {
    /// Build server connection pool, tool server, and return a handle.
    ///
    /// The tool server starts with zero sessions; all sessions are bound dynamically via `session.bind` at runtime.
    /// The tool server run loop and notification listener are NOT started here.
    /// Call [`Self::set_server_task`] and [`Self::set_notification_task`] after spawning.
    pub(crate) async fn connect(
        config: &HubConfig,
        ws: HubWsTiming,
        tool_handlers: Vec<std::sync::Arc<dyn ToolServerHandler>>,
        server_metadata: Option<serde_json::Value>,
        session_handler_resolver: Option<fuigo_computer_hub_sdk::SessionHandlerResolver>,
        on_session_unbound: Option<std::sync::Arc<fuigo_computer_hub_sdk::SessionUnboundCallback>>,
    ) -> Result<Self, ClientError> {
        // The SDK's reconnect actor retains this immutable destination; query
        // role enrichment does not change its origin. Re-admit every new config.
        fuigo_extra_ca::dispatch::check_url(&config.url)
            .map_err(|error| ClientError::InvalidConfig(error.to_string()))?;
        let pool = HubConnectionPool::new();
        let server_url = config.url.clone();
        let mut server_builder = ToolServerBuilder::default()
            .pool(pool.clone())
            .url(server_url)
            .auth_provider(config.auth.clone())
            .allow_insecure_ws(config.allow_insecure_ws)
            .binary_version(fuigo_version::VERSION)
            .image_capabilities(
                crate::image_capabilities::image_capabilities()
                    .wire()
                    .to_vec(),
            )
            .with_ws_ping_interval(ws.ping);
        if let Some(schedule) = ws.reconnect_backoff {
            server_builder = server_builder.with_reconnect_backoff(schedule);
        }
        if let Some(deadline) = ws.liveness_deadline {
            server_builder = server_builder.with_ws_liveness_deadline(deadline);
        }
        let activity_tracker = config.activity_tracker.clone();
        if activity_tracker.is_some() {
            server_builder = server_builder.on_reconnect(move |_| {
                if let Some(tracker) = &activity_tracker {
                    tracker.poke();
                }
            });
        }
        if let Some(diag) = config.diag.clone() {
            let on_connect = diag.clone();
            let on_disconnect = diag.clone();
            let on_terminal_close = diag.clone();
            server_builder = server_builder
                .reconnect_after_terminal_close_codes([CLOSE_CODE_SANDBOX_TERMINATED])
                .on_connect(move || on_connect.set_connected())
                .on_disconnect(move || on_disconnect.set_disconnected())
                .on_terminal_close(move |code| on_terminal_close.set_terminal_close(code))
                .on_reconnect_settled(move || {
                    diag.revive_connected(&[CLOSE_CODE_SANDBOX_TERMINATED]);
                });
        }
        if let Some(ref id) = config.server_id {
            server_builder = server_builder.server_id(parse_server_id(id)?);
        }
        for handler in tool_handlers {
            server_builder = server_builder.tool_dyn(handler);
        }
        if let Some(meta) = server_metadata {
            server_builder = server_builder.metadata(meta);
        }
        if let Some(resolver) = session_handler_resolver {
            server_builder = server_builder.session_handler_resolver(resolver);
        }
        if let Some(cb) = on_session_unbound {
            server_builder = server_builder.on_session_unbound(move |sid| cb(sid));
        }
        let server = server_builder.build().await?;
        Ok(Self {
            server,
            pool,
            server_task: None,
            notification_task: None,
            event_publisher_task: None,
            activity_feed_task: None,
            status_publisher_task: None,
            session_bind_task: None,
            codebase_index_forwarder_task: None,
            client_ext_forwarder_task: None,
            tool_defs_forwarder_task: None,
        })
    }
    /// Attach the background tool server run loop task.
    pub(crate) fn set_server_task(&mut self, task: JoinHandle<()>) {
        self.server_task = Some(task);
    }
    /// Attach the background notification listener task.
    pub(crate) fn set_notification_task(&mut self, task: JoinHandle<()>) {
        self.notification_task = Some(task);
    }
    /// Attach the background workspace event publisher task.
    pub(crate) fn set_event_publisher_task(&mut self, task: JoinHandle<()>) {
        self.event_publisher_task = Some(task);
    }
    /// Attach the background activity-feed drain task.
    pub(crate) fn set_activity_feed_task(&mut self, task: JoinHandle<()>) {
        self.activity_feed_task = Some(task);
    }
    /// Attach the background status publisher task.
    pub(crate) fn set_status_publisher_task(&mut self, task: JoinHandle<()>) {
        self.status_publisher_task = Some(task);
    }
    /// Attach the background codebase-index event forwarder task.
    pub(crate) fn set_codebase_index_forwarder_task(&mut self, task: JoinHandle<()>) {
        self.codebase_index_forwarder_task = Some(task);
    }
    /// Attach the background client ext-notification forwarder task.
    pub(crate) fn set_client_ext_forwarder_task(&mut self, task: JoinHandle<()>) {
        self.client_ext_forwarder_task = Some(task);
    }
    /// Attach the background tool-definitions event forwarder task.
    pub(crate) fn set_tool_defs_forwarder_task(&mut self, task: JoinHandle<()>) {
        self.tool_defs_forwarder_task = Some(task);
    }
    /// Cooperative shutdown with timeout.
    ///
    /// 1. Shuts down the tool server (unregisters tools + sessions).
    /// 2. Aborts background tasks.
    ///
    /// The shutdown call is guarded by a 5-second timeout to prevent blocking indefinitely if the server is unreachable.
    pub(crate) async fn shutdown(self) {
        const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
        match tokio::time::timeout(SHUTDOWN_TIMEOUT, self.server.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "tool server shutdown error"),
            Err(_) => tracing::warn!("tool server shutdown timed out"),
        }
        if let Some(task) = self.server_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.notification_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.event_publisher_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.activity_feed_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.status_publisher_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.session_bind_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.codebase_index_forwarder_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.client_ext_forwarder_task {
            task.abort();
            let _ = task.await;
        }
        if let Some(task) = self.tool_defs_forwarder_task {
            task.abort();
            let _ = task.await;
        }
    }
}
/// [`ToolServerHandler`] for an individual tool, dispatched to the workspace session matching the `session_id`.
///
/// One instance is created per tool discovered from the workspace's `default_tool_config`.
/// The server sees individual tools (bash, read_file, etc.) and routes `tool_call_request` frames directly by `tool_id`.
/// No meta-wrapper, no envelope: the server has full per-tool visibility for routing, listing, and per-session binding.
///
/// Sessions must be bound via `session.bind` before tool calls are accepted.
/// There is no implicit default session.
pub(crate) struct SessionRoutedToolHandler {
    tool_id: ToolId,
    desc: ToolDescription,
    semantic_kind: Option<fuigo_tools::types::tool::ToolKind>,
    schema: Option<Value>,
    workspace: WorkspaceHandle,
}
impl SessionRoutedToolHandler {
    pub(crate) fn new(
        name: String,
        desc: ToolDescription,
        semantic_kind: Option<fuigo_tools::types::tool::ToolKind>,
        schema: Option<Value>,
        workspace: WorkspaceHandle,
    ) -> Result<Self, fuigo_tool_protocol::IdError> {
        Ok(Self {
            tool_id: ToolId::new(name)?,
            desc,
            semantic_kind,
            schema,
            workspace,
        })
    }
    fn name(&self) -> &str {
        self.tool_id.as_str()
    }
    #[cfg(test)]
    pub(crate) fn permission_access(&self, args: &Value) -> Option<crate::permission::AccessKind> {
        crate::permission::access_kind_for_hub_tool(self.semantic_kind, self.name(), args)
    }
    /// P173: everything this call touches, for the local policy: the toolset's own classification of the parsed input
    /// (the same [`AccessKind::from`](crate::permission::AccessKind) a local call gets, after parameter renames and for
    /// whichever implementation backs this name), plus the name-based accesses of
    /// [`hub_policy_accesses`](crate::permission::hub_policy_accesses).
    ///
    /// A typed built-in is judged by its parsed input alone (every batch entry and patch target included); the
    /// name-based list is added only where the toolset's classification is generic (a runtime-registered or MCP tool)
    /// or the name is unknown. `toolset` is the snapshot the call will also run on. Arguments that do not parse fail
    /// here with the parse error: the call could not run with them anyway.
    #[cfg(test)]
    async fn policy_accesses(
        &self,
        toolset: &fuigo_tools::registry::types::FinalizedToolset,
        args: &Value,
    ) -> Result<Vec<crate::permission::AccessKind>, ToolError> {
        Ok(self.policy_input(toolset, args).await?.accesses)
    }
    /// The call's accesses (see `policy_accesses`) plus what else the check needs to know about the call: where a bash runs (its
    /// `workdir`) and whether the search tool behind the name applies the Read-deny excludes itself.
    ///
    /// Everything is read from the arguments as the tool receives them (after the toolset's parameter renames, Grok
    /// #3): the parsed input for typed tools, and the renamed arguments for the name-based accesses.
    async fn policy_input(
        &self,
        toolset: &fuigo_tools::registry::types::FinalizedToolset,
        args: &Value,
    ) -> Result<HubCallInput, ToolError> {
        use fuigo_tools::types::ToolInput;
        let canonical = toolset
            .canonical_params(self.name(), args)
            .unwrap_or_else(|| args.clone());
        let by_name =
            || crate::permission::hub_policy_accesses(self.semantic_kind, self.name(), &canonical);
        let input = match toolset.try_parse(self.name(), args).await {
            Ok(input) => input,
            // An unknown tool is reported by the dispatch below, unchanged.
            Err(e) if e.kind == ToolErrorKind::NotFound => {
                return Ok(HubCallInput {
                    workdir: hub_bash_workdir(&by_name(), None, &canonical),
                    accesses: by_name(),
                    search_excludes_applied: false,
                    patch_targets: crate::permission::hub_patch_targets_by_name(
                        self.name(),
                        &canonical,
                    ),
                    read_targets: None,
                });
            }
            Err(e) => return Err(e),
        };
        let mut accesses = crate::permission::hub_input_accesses(&input);
        // P184: the patch targets judged per file come from the parsed input of a typed `apply_patch`, and from the
        // renamed arguments of a generic tool named `apply_patch`.
        let mut patch_targets = crate::permission::hub_patch_targets(&input);
        if crate::permission::hub_input_is_generic(&input) {
            accesses.extend(by_name());
            patch_targets = patch_targets
                .or_else(|| crate::permission::hub_patch_targets_by_name(self.name(), &canonical));
        }
        let parsed_workdir = match &input {
            ToolInput::Bash(b) => b.workdir.clone(),
            _ => None,
        };
        // The search tools that pass the Read-deny globs to ripgrep as excludes: the native grep, codex
        // `grep_files`, and the OpenCode `grep` / `glob` (dynamic inputs, told apart by their registry id). Anything
        // else that searches (an MCP or runtime tool named like one) is walked without trusting an exclude.
        let registry_id = toolset.registry_id_for_tool_name(self.name());
        let search_excludes_applied = match &input {
            ToolInput::Grep(_) | ToolInput::CodexGrepFiles(_) => true,
            ToolInput::Dynamic(_) => registry_id
                .as_deref()
                .is_some_and(|id| id == "grep" || id == "glob"),
            _ => false,
        };
        // The OpenCode `grep` and `glob` are dynamic inputs, which the local classification reads as a plain `Read` of
        // the root, and the name-based supplement only sees them under their own names: judge them as the searches
        // they are, from the renamed arguments, whatever name the hub exposes them under. `glob` lists what its
        // `pattern` matches with `rg --files --glob <pattern>`, which also reaches ignored files, so the walk uses that
        // pattern; `grep` filters by `include`.
        if matches!(input, ToolInput::Dynamic(_))
            && let Some(filter_key) = match registry_id.as_deref() {
                Some("grep") => Some("include"),
                Some("glob") => Some("pattern"),
                _ => None,
            }
        {
            let arg = |k: &str| {
                canonical
                    .get(k)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            accesses.retain(|a| !matches!(a, crate::permission::AccessKind::Grep { .. }));
            accesses.push(crate::permission::AccessKind::Grep {
                path: arg("path"),
                glob: arg(filter_key),
            });
        }
        Ok(HubCallInput {
            workdir: hub_bash_workdir(&accesses, parsed_workdir, &canonical),
            accesses,
            search_excludes_applied,
            patch_targets,
            read_targets: crate::permission::read_targets_for(&input),
        })
    }
}
/// What [`SessionRoutedToolHandler::policy_input`] found out about one call.
struct HubCallInput {
    accesses: Vec<crate::permission::AccessKind>,
    /// The directory a bash runs in when it is not the session cwd.
    workdir: Option<String>,
    search_excludes_applied: bool,
    /// An `apply_patch` call's targets, or why its patch is refused (P184); `None` for any other call.
    patch_targets: Option<Result<Vec<String>, String>>,
    /// The files the call's reader opens (P198).
    read_targets: Option<crate::permission::ReadTargets>,
}
/// Where a bash call runs when it names a directory: the parsed input's `workdir`, else the renamed argument (a
/// generic bash). `None` for a call that is not a bash.
fn hub_bash_workdir(
    accesses: &[crate::permission::AccessKind],
    parsed: Option<String>,
    canonical: &Value,
) -> Option<String> {
    if !accesses
        .iter()
        .any(|a| matches!(a, crate::permission::AccessKind::Bash(_)))
    {
        return None;
    }
    parsed
        .or_else(|| {
            canonical
                .get("workdir")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|w| !w.is_empty())
}
/// Facts about one hub-routed call that the policy check needs besides its accesses.
#[derive(Debug, Default, Clone)]
pub(crate) struct HubCallFacts {
    /// Where the call runs when it is not the session cwd (a bash `workdir`); judged in addition to the session cwd.
    pub(crate) exec_cwd: Option<std::path::PathBuf>,
    /// The toolset's display cwd, which the tools use to resolve model paths.
    pub(crate) display_cwd: Option<std::path::PathBuf>,
    /// Whether the search tool applies the Read-deny excludes itself.
    pub(crate) search_excludes_applied: bool,
    /// An `apply_patch` call's targets, judged per file as a local patch is, or why the patch is refused (it does not
    /// parse, or writes nothing), as a local one is (P184).
    pub(crate) patch_targets: Option<Result<Vec<String>, String>>,
    /// The files the call's reader opens (P198), judged in every spelling as a local read is.
    pub(crate) read_targets: Option<crate::permission::ReadTargets>,
    /// The sandbox's cover for this call, read afresh as the call was classified: `Some` only while its command
    /// is really wrapped by a backend under `enforce` (see `permission::sandbox_card`).
    pub(crate) sandbox_cover: Option<crate::permission::SandboxCover>,
}
/// P173: a hub-routed call answers to the workspace's local permission policy (the same rules, protected paths and
/// side-effecting-tool floor as a local call), with or without `FUIGO_HITL_PERMISSION_LIVE`. See
/// `hub_policy_verdict`.
///
/// `accesses` are judged (built from the real, path-virtualized arguments the tool will see); `prompt_accesses` are
/// the same accesses built from the model-view arguments, shown in the hub prompt. `facts` carry where the call runs
/// when it is not the session cwd (a bash `workdir`), the display cwd model paths resolve against, and whether the
/// search tool applies the Read-deny excludes itself. The policy is resolved per call from the session's
/// cwd, so a config edit applies to the next call. Every access that needs approval is asked for on its own; one
/// refusal refuses the call. Returns the resolved Read-deny globs, which the caller hands to this call's search, and
/// how the call was approved ([`HubCleared`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn enforce_hub_policy(
    workspace: &WorkspaceHandle,
    session: &crate::session::WorkspaceSession,
    session_id: &str,
    call_id: &str,
    tool_name: &str,
    accesses: &[crate::permission::AccessKind],
    prompt_accesses: &[crate::permission::AccessKind],
    facts: HubCallFacts,
) -> Result<HubCleared, ToolError> {
    // What the denial keys need, copied before `facts` is consumed (no hashing here).
    let basis = (
        facts.patch_targets.clone(),
        facts.read_targets.clone(),
        facts.display_cwd.clone(),
    );
    let result = enforce_hub_policy_inner(
        workspace,
        session,
        session_id,
        call_id,
        tool_name,
        accesses,
        prompt_accesses,
        facts,
    )
    .await;
    // S7.1 (hub-routed path): the SAME recording rule as `PermissionHandle::request` (`records_denial`): an explicit human
    // reject, a policy or guard deny, a shown-then-cancelled prompt and a human follow-up are denials the session
    // remembers (kind and hash only); a prompt error or timeout, a prompt never shown and a failed check are not.
    match result {
        Ok(cleared) => Ok(cleared),
        Err((e, cause)) => {
            if e.kind == ToolErrorKind::PermissionDenied && crate::permission::records_denial(cause)
            {
                let keys = hub_denial_keys(session, accesses, basis.0, basis.1, basis.2, false)
                    .await
                    .unwrap_or_default();
                session
                    .peer_influence()
                    .denials()
                    .record_keys(keys, crate::permission::peer_denials::mono_secs());
            }
            Err(e)
        }
    }
}

/// A hub refusal and how it ended (an internal enum, not on the wire).
type HubRefusal = (ToolError, crate::permission::DenialCause);

/// The denial keys of every access of a hub-routed call, resolved as the packet 6 guard resolves targets (off the async
/// worker: symlinks are followed). Flattened into one key set; `matching` false: the recording keys, capped at the
/// per-denial limit; true: the keys a request is matched by (either spelling), uncapped.
async fn hub_denial_keys(
    session: &crate::session::WorkspaceSession,
    accesses: &[crate::permission::AccessKind],
    patch_targets: Option<Result<Vec<String>, String>>,
    read_targets: Option<crate::permission::ReadTargets>,
    display_cwd: Option<std::path::PathBuf>,
    matching: bool,
) -> Result<Vec<crate::permission::DenialKey>, tokio::task::JoinError> {
    let (accesses, cwd) = (accesses.to_vec(), session.cwd().to_path_buf());
    let edit_targets = match patch_targets {
        Some(Ok(t)) if !t.is_empty() => Some(crate::permission::EditTargets::Paths(t)),
        _ => None,
    };
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if accesses.iter().any(
            |a| matches!(a, crate::permission::AccessKind::Bash(c) if c == "__p7r3_panic_keys__"),
        ) {
            panic!("test: denial key computation panics");
        }
        let mut keys: Vec<crate::permission::DenialKey> = Vec::new();
        for a in &accesses {
            let ks = if matching {
                crate::permission::match_keys_for(
                    a,
                    edit_targets.as_ref(),
                    read_targets.as_ref(),
                    &cwd,
                    display_cwd.as_deref(),
                )
            } else {
                crate::permission::denial_keys_for(
                    a,
                    edit_targets.as_ref(),
                    read_targets.as_ref(),
                    &cwd,
                    display_cwd.as_deref(),
                )
            };
            for k in ks {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        // A recorded denial is capped; a match set is not (either spelling of each target must stay).
        if matching {
            keys
        } else {
            crate::permission::cap_keys(keys)
        }
    })
    .await
}

#[allow(clippy::too_many_arguments)]
async fn enforce_hub_policy_inner(
    workspace: &WorkspaceHandle,
    session: &crate::session::WorkspaceSession,
    session_id: &str,
    call_id: &str,
    tool_name: &str,
    accesses: &[crate::permission::AccessKind],
    prompt_accesses: &[crate::permission::AccessKind],
    facts: HubCallFacts,
) -> Result<HubCleared, HubRefusal> {
    use crate::permission::{DenialCause, HubPolicyContext, hub_policy_verdict_all};
    // 1.0.36 item a (R2): a session governed by a launch policy runs standalone; hub routing never handles its calls,
    // whatever the accesses or always-approve say.
    if crate::permission::launch_policy::governs(session.launch_policy_governed()) {
        tracing::info!(
            tool = %tool_name,
            session = %session_id,
            call_id = %call_id,
            "hub tool call refused: a launch permission policy governs this session"
        );
        return Err((
            ToolError::new(
                ToolErrorKind::PermissionDenied,
                "tool call refused: a launch permission policy governs this session, so hub routing is refused (route_refused)",
            ),
            DenialCause::Policy,
        ));
    }
    // P184: a patch that does not parse, or writes nothing, is refused in every mode before anything is judged.
    let patch_targets = match facts.patch_targets {
        Some(Err(message)) => {
            let reason = format!("apply_patch refused: {message}");
            tracing::info!(
                tool = %tool_name,
                session = %session_id,
                call_id = %call_id,
                %reason,
                "hub tool call refused by the local permission policy"
            );
            return Err((
                ToolError::new(
                    ToolErrorKind::PermissionDenied,
                    format!("tool call refused by the local permission policy: {reason}"),
                ),
                DenialCause::Policy,
            ));
        }
        Some(Ok(targets)) => targets,
        None => Vec::new(),
    };
    if accesses.is_empty() {
        return Ok(HubCleared {
            deny_read_globs: Vec::new(),
            approved_without_grant: true,
        });
    }
    let session_cwd = session.cwd().to_path_buf();
    // S6.3 (hub-routed path): a peer-influenced session's protected edits are denied before the hub verdict, whatever
    // always-approve says. Edit-class accesses only; the shell is PART B (S6.4).
    if session.peer_influence().is_set() {
        // Every access is judged (a patch's targets apply to each edit access), off the async worker: the guard resolves symlinks.
        let (accesses, targets, cwd, display) = (
            accesses.to_vec(),
            (!patch_targets.is_empty())
                .then(|| crate::permission::EditTargets::Paths(patch_targets.clone())),
            session_cwd.clone(),
            facts.display_cwd.clone(),
        );
        let denial = match tokio::task::spawn_blocking(move || {
            accesses.iter().find_map(|a| {
                crate::permission::peer_guard::peer_guard_denial(
                    a,
                    targets.as_ref(),
                    &cwd,
                    display.as_deref(),
                )
            })
        })
        .await
        {
            Ok(denial) => denial,
            // The check did not finish: deny rather than let a protected edit through.
            Err(_) => Some(crate::permission::peer_guard::peer_guard_denial_text(
                "(unchecked)",
            )),
        };
        if let Some(reason) = denial {
            return Err((
                ToolError::new(ToolErrorKind::PermissionDenied, reason),
                DenialCause::Policy,
            ));
        }
    }
    // S7.3 (hub-routed path): an access that matches a denial carried by a released peer message is refused before the hub
    // verdict, whatever always-approve says. A session that carries nothing computes no keys.
    if session.peer_influence().denials().has_carried() {
        match hub_denial_keys(
            session,
            accesses,
            Some(Ok(patch_targets.clone())),
            facts.read_targets.clone(),
            facts.display_cwd.clone(),
            true,
        )
        .await
        {
            Ok(keys) => {
                if let Some(hit) = session.peer_influence().denials().match_carried_any(&keys) {
                    return Err((
                        ToolError::new(
                            ToolErrorKind::PermissionDenied,
                            crate::permission::peer_denials::laundering_refused_text(&hit.kind),
                        ),
                        DenialCause::Policy,
                    ));
                }
            }
            // The key check did not finish with a list carried: fail closed, as the packet 6 guard does. The refusal is the
            // generic `laundering_refused` text (no hit is queued: no key matched).
            Err(_) => {
                return Err((
                    ToolError::new(
                        ToolErrorKind::PermissionDenied,
                        crate::permission::peer_denials::laundering_refused_text("(unchecked)"),
                    ),
                    DenialCause::ManagerFailure,
                ));
            }
        }
    }
    // u35 t1 (design d2 §4.3): the session folder's project tier only when this host trusts that folder (read from
    // this host's own store, never from a message); and the same policy without it, for a shell command whose folder
    // is not trusted.
    let project_trusted = crate::folder_trust::dir_trust(&session_cwd).is_trusted();
    let base_config =
        crate::permission::resolution::resolve_permission_config_with_fallback(&session_cwd, false)
            .await;
    let config = if project_trusted {
        crate::permission::resolution::resolve_permission_config_with_fallback(&session_cwd, true)
            .await
    } else {
        base_config.clone()
    };
    let outside_guard =
        crate::permission::hub_outside_guard(&session_cwd, base_config.as_ref(), config.as_ref());
    let base_prompt_policy = base_config
        .as_ref()
        .map(|c| c.prompt_policy)
        .unwrap_or_default();
    let base_policy = base_config.map(crate::permission::CompiledPolicy::new);
    let deny_read_globs = config
        .as_ref()
        .map(crate::permission::resolution::deny_read_globs_from_config)
        .unwrap_or_default();
    let search_excludes_applied = facts.search_excludes_applied;
    let walk_searches = config
        .as_ref()
        .is_some_and(|c| crate::permission::hub_searches_need_walk(c, search_excludes_applied));
    let prompt_policy = config.as_ref().map(|c| c.prompt_policy).unwrap_or_default();
    let policy = config.map(crate::permission::CompiledPolicy::new);
    // The managed always-approve pin clamps hub always-approve exactly as it clamps the local one.
    let yolo =
        session.yolo_mode() && crate::permission::resolution::yolo_disabled_by_policy().is_none();
    let default_prompts = crate::permission::hitl_permission_live_enabled();
    let judged = accesses.to_vec();
    let sandbox_cover = facts.sandbox_cover.clone();
    let excludes = deny_read_globs.clone();
    // A `workdir` is judged as well as, never instead of, the session cwd: a tool that ignores the argument runs in the
    // session cwd, so the call must pass in both.
    let mut cwds = vec![session_cwd.clone()];
    cwds.extend(facts.exec_cwd.filter(|w| *w != cwds[0]));
    // R-145(4): a persistent shell starts a command where its last `cd` left it; the session fence judges it there too.
    let shell_cwd = if judged
        .iter()
        .any(|a| matches!(a, crate::permission::AccessKind::Bash(_)))
    {
        session.terminal_backend().get_shell_cwd().await
    } else {
        None
    };
    let fence_cwd = session_cwd.clone();
    let display_cwd = facts.display_cwd;
    // Every spelling of the files a read opens, as the local manager judges them (P198).
    let read_spellings = crate::permission::hub_read_spellings(
        &cwds[0],
        display_cwd.as_deref(),
        facts.read_targets.as_ref(),
    )
    .await;
    // The verdict can scan repository config (ambient git risk) and walk a search's files: keep it off the async
    // workers.
    let verdict = tokio::task::spawn_blocking(move || {
        crate::permission::hub_verdict_over_run_dirs(&cwds, |cwd| {
            let ctx = HubPolicyContext {
                policy: policy.as_ref(),
                prompt_policy,
                base_policy: base_policy.as_ref(),
                base_prompt_policy,
                cwd,
                session_cwd: &fence_cwd,
                shell_cwd: shell_cwd.as_deref(),
                display_cwd: display_cwd.as_deref(),
                yolo,
                default_prompts,
                search_excludes: &excludes,
                search_excludes_applied,
                walk_searches,
                patch_targets: &patch_targets,
                read_spellings: &read_spellings,
                sandbox_cover: sandbox_cover.as_ref(),
                outside: outside_guard.as_ref(),
            };
            hub_policy_verdict_all(&judged, &ctx)
        })
    })
    .await;
    let verdict = match verdict {
        Ok(verdict) => verdict,
        Err(e) => crate::permission::HubCallVerdict {
            denied: Some((format!("the permission check did not complete: {e}"), 0)),
            asks: Vec::new(),
            approved_without_grant: true,
        },
    };
    let check_failed = verdict
        .denied
        .as_ref()
        .is_some_and(|(r, _)| r.starts_with("the permission check did not complete"));
    if let Some((reason, _)) = verdict.denied {
        tracing::info!(
            tool = %tool_name,
            session = %session_id,
            call_id = %call_id,
            %reason,
            "hub tool call refused by the local permission policy"
        );
        return Err((
            ToolError::new(
                ToolErrorKind::PermissionDenied,
                format!("tool call refused by the local permission policy: {reason}"),
            ),
            if check_failed {
                DenialCause::ManagerFailure
            } else {
                DenialCause::Policy
            },
        ));
    }
    let cleared = HubCleared {
        deny_read_globs,
        approved_without_grant: verdict.approved_without_grant,
    };
    if verdict.asks.is_empty() {
        return Ok(cleared);
    }
    let transport = workspace.hub_server_blocking().await.and_then(|server| {
        crate::permission::ToolServerPermissionTransport::from_session_id(server, session_id)
    });
    crate::permission::settle_hub_asks_caused(
        transport
            .as_ref()
            .map(|t| t as &dyn crate::permission::PermissionHookTransport),
        &verdict.asks,
        accesses,
        prompt_accesses,
        call_id,
        tool_name,
        Some(&session_cwd),
    )
    .await?;
    Ok(cleared)
}

/// u35 g9: a hub-routed call the local policy cleared: the Read-deny globs its search applies, and whether some part
/// of it was allowed without a grant ([`fuigo_tools::sandbox_launch::ApprovedWithoutGrant`]), carried to the shell
/// runner with the call. Accesses the hub prompt settled were the user's answer and do not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HubCleared {
    pub(crate) deny_read_globs: Vec<String>,
    pub(crate) approved_without_grant: bool,
}
/// P173: a session MCP server's tool as advertised to the hub, gated by the local permission policy like every other
/// hub-routed call. The bridge handlers that `workspace.configure_mcp` and the bind-time MCP set advertise would
/// otherwise reach the MCP server directly.
pub(crate) struct McpPolicyGatedHandler {
    inner: Arc<dyn ToolServerHandler>,
    /// `server__tool`, the name local MCP rules match.
    mcp_name: String,
    workspace: WorkspaceHandle,
}
impl McpPolicyGatedHandler {
    pub(crate) fn new(inner: Arc<dyn ToolServerHandler>, workspace: WorkspaceHandle) -> Self {
        let tool_id = inner.tool_id();
        let mcp_name = match inner.description().namespace {
            Some(namespace) => format!(
                "{namespace}{}{}",
                crate::permission::MCP_TOOL_NAME_DELIMITER,
                tool_id.as_str()
            ),
            None => tool_id.as_str().to_owned(),
        };
        Self {
            inner,
            mcp_name,
            workspace,
        }
    }
}
#[async_trait]
impl ToolServerHandler for McpPolicyGatedHandler {
    fn tool_id(&self) -> ToolId {
        self.inner.tool_id()
    }
    fn description(&self) -> ToolDescription {
        self.inner.description()
    }
    fn input_schema(&self) -> Option<Value> {
        self.inner.input_schema()
    }
    async fn handle_call(&self, ctx: ToolCallContext, args: Value) -> ToolStream<TypedToolOutput> {
        let Some(session_id) = ctx
            .extensions
            .get::<fuigo_tool_runtime::SessionContext>()
            .map(|s| s.0.clone())
        else {
            return terminal_only(Err(ToolError::new(
                ToolErrorKind::InvalidArguments,
                "tool_call_request missing session_id",
            )));
        };
        let Some(session) = self.workspace.session(&session_id) else {
            return terminal_only(Err(ToolError::new(
                ToolErrorKind::InvalidArguments,
                format!("session not bound: {session_id}"),
            )));
        };
        let call_id = ctx.call_id.to_string();
        let access = [crate::permission::AccessKind::MCPTool {
            name: self.mcp_name.clone(),
            input: args.clone(),
        }];
        if let Err(e) = enforce_hub_policy(
            &self.workspace,
            &session,
            &session_id,
            &call_id,
            &self.mcp_name,
            &access,
            &access,
            HubCallFacts::default(),
        )
        .await
        {
            return terminal_only(Err(e));
        }
        self.inner.handle_call(ctx, args).await
    }
}
/// P173: the hub registry a session's MCP tools are advertised through; every handler it registers is wrapped in
/// [`McpPolicyGatedHandler`].
pub(crate) struct PolicyGatedRegistry {
    pub(crate) server: ToolServer,
    pub(crate) workspace: WorkspaceHandle,
}
impl crate::mcp::HubToolRegistry for PolicyGatedRegistry {
    async fn register_tool_dynamic(
        &self,
        handler: Arc<dyn ToolServerHandler>,
        sessions: Vec<fuigo_tool_protocol::SessionId>,
        life: u64,
    ) -> Result<(), ClientError> {
        let gated: Arc<dyn ToolServerHandler> =
            Arc::new(McpPolicyGatedHandler::new(handler, self.workspace.clone()));
        self.server
            .register_tool_dynamic(gated, sessions, life)
            .await
    }
    async fn unregister_tool_dynamic(
        &self,
        tool_id: &ToolId,
        session_id: &fuigo_tool_protocol::SessionId,
        life: u64,
    ) -> Result<bool, ClientError> {
        self.server
            .unregister_tool_dynamic(tool_id, session_id, life)
            .await
    }
}
/// RAII guard that brackets a tool call's activity-tracker accounting.
///
/// [`SessionRoutedToolHandler::handle_call`] moves this guard into the stream it returns.
/// [`ActivityTracker::tool_call_started`](crate::activity::ActivityTracker::tool_call_started) fires at stream construction.
/// The guard's [`Drop`] calls [`tool_call_completed`](crate::activity::ActivityTracker::tool_call_completed).
/// Completion bookkeeping fires whether the stream reaches its terminal item *or* the consumer drops the stream early (e.g. harness disconnect).
struct CallCompletedGuard {
    tracker: Arc<crate::activity::ActivityTracker>,
    call_id: String,
    session_id: Option<String>,
    outcome: fuigo_session_events::ToolOutcome,
}
impl CallCompletedGuard {
    fn new(
        tracker: Arc<crate::activity::ActivityTracker>,
        call_id: String,
        session_id: Option<String>,
    ) -> Self {
        Self {
            tracker,
            call_id,
            session_id,
            outcome: fuigo_session_events::ToolOutcome::Cancelled,
        }
    }
    fn set_outcome(&mut self, outcome: fuigo_session_events::ToolOutcome) {
        self.outcome = outcome;
    }
}
impl Drop for CallCompletedGuard {
    fn drop(&mut self) {
        self.tracker
            .tool_call_completed(&self.call_id, self.session_id.as_deref(), self.outcome);
    }
}
#[async_trait]
impl ToolServerHandler for SessionRoutedToolHandler {
    fn tool_id(&self) -> ToolId {
        self.tool_id.clone()
    }
    fn description(&self) -> ToolDescription {
        self.desc.clone()
    }
    fn input_schema(&self) -> Option<Value> {
        self.schema.clone()
    }
    async fn handle_call(&self, ctx: ToolCallContext, args: Value) -> ToolStream<TypedToolOutput> {
        let tool_id = self.tool_id();
        let hub_session = ctx
            .extensions
            .get::<fuigo_tool_runtime::SessionContext>()
            .map(|s| s.0.clone());
        let tracker = &self.workspace.shared.activity_tracker;
        if tracker.is_draining() {
            return terminal_only(Err(ToolError::new(
                ToolErrorKind::TerminalError,
                "workspace is draining — no new tool calls accepted",
            )));
        }
        let session_id = match &hub_session {
            Some(sid) => sid.as_str(),
            None => {
                return terminal_only(Err(ToolError::new(
                    ToolErrorKind::InvalidArguments,
                    "tool_call_request missing session_id",
                )));
            }
        };
        let session = match self.workspace.session(session_id) {
            Some(s) => s,
            None => {
                return terminal_only(Err(ToolError::new(
                    ToolErrorKind::InvalidArguments,
                    format!("session not bound: {session_id}"),
                )));
            }
        };
        let call_id = ctx.call_id.to_string();
        let virt = session.path_virtualization().cloned();
        let real_args = match &virt {
            Some(v) => v.rewrite_json_inbound(args.clone()),
            None => args.clone(),
        };
        // One toolset snapshot from the permission check to the dispatch: a rebind while the hub prompt is open cannot
        // swap in another implementation than the one that was judged.
        let toolset = session.toolset();
        let input = match self.policy_input(&toolset, &real_args).await {
            Ok(input) => input,
            Err(e) => return terminal_only(Err(e)),
        };
        let accesses = input.accesses;
        let prompt_accesses = match &virt {
            Some(_) => self
                .policy_input(&toolset, &args)
                .await
                .map(|i| i.accesses)
                .unwrap_or_default(),
            None => accesses.clone(),
        };
        // A bash `workdir` (after renames, Grok #3) is where the command runs: judge it there too, resolved the way
        // the OpenCode bash resolves it (absolute, or under the session cwd).
        let exec_cwd = input.workdir.map(|w| session.cwd().join(w));
        let display_cwd = toolset
            .resources
            .lock()
            .await
            .get::<fuigo_tools::types::resources::DisplayCwd>()
            .map(|d| d.0.clone());
        let facts = HubCallFacts {
            exec_cwd,
            display_cwd,
            search_excludes_applied: input.search_excludes_applied,
            patch_targets: input.patch_targets,
            read_targets: input.read_targets,
            sandbox_cover: None,
        };
        // The folder's sandbox: engaged (its mode resolved afresh) before the call is classified
        let (sandbox, mode) = match self.workspace.shared.sandbox() {
            Some(sandbox) => match sandbox.engage_unless_off().await {
                crate::sandbox::SandboxMode::Off => (None, None),
                mode => (Some(sandbox), Some(mode)),
            },
            None => (None, None),
        };
        let tool = toolset
            .get_tool_metadata(self.name())
            .map(|tool| (tool.kind(), tool.tool_namespace()));
        let path = crate::permission::SandboxPath::for_tool(tool, mode)
            .for_call(&session, self.name(), &real_args)
            .await;
        // Under `enforce` a file tool never writes a sandbox mode layer: refused before the
        // permission policy can ask the owner to approve what would be refused anyway
        if path == crate::permission::SandboxPath::None
            && let Some(sandbox) = &sandbox
            && let Err(refused) = crate::permission::refuse_mode_layer_write(
                sandbox,
                &session,
                self.name(),
                &real_args,
            )
            .await
        {
            return terminal_only(Err(refused));
        }
        // The sandbox's cover for this call, from the mode and path just read for it (the same mode the call is
        // pinned to below): only a command really wrapped under `enforce` gets one.
        let facts = HubCallFacts {
            sandbox_cover: crate::permission::SandboxCover::for_call(
                sandbox.as_deref(),
                mode,
                path,
            ),
            ..facts
        };
        let HubCleared {
            deny_read_globs,
            approved_without_grant,
        } = match enforce_hub_policy(
            &self.workspace,
            &session,
            session_id,
            &call_id,
            self.name(),
            &accesses,
            &prompt_accesses,
            facts,
        )
        .await
        {
            Ok(cleared) => cleared,
            Err(e) => return terminal_only(Err(e)),
        };
        let args = real_args;
        // Pin the call's mode before it dispatches, so a flip of the folder's mode between here and
        // the spawn cannot lower it. A call the table has no room for runs unpinned only when
        // that is no weaker than its dispatch mode.
        if path.follows_result_path()
            && let (Some(sandbox), Some(mode)) = (&sandbox, mode)
            && let Err(error) = sandbox.pin_mode_exact(
                &fuigo_sandbox::command::CallId::tool(call_id.as_str()),
                mode,
            )
        {
            if path == crate::permission::SandboxPath::Gated
                || !matches!(error, crate::sandbox::WorkspaceSandboxError::CallTableFull)
            {
                return terminal_only(Err(ToolError::new(
                    ToolErrorKind::ConcurrencyLimit,
                    error.to_string(),
                )));
            }
            if !sandbox.floor_mode(
                &fuigo_sandbox::command::CallId::tool(call_id.as_str()),
                mode,
            ) {
                return terminal_only(Err(ToolError::new(
                    ToolErrorKind::ConcurrencyLimit,
                    error.to_string(),
                )));
            }
            tracing::warn!(
                call_id = %call_id,
                %error,
                "no room to pin the call; it runs unpinned, no weaker than its dispatch mode"
            );
        }
        tracing::debug!(
            tool = %self.name(),
            call_id = %call_id,
            session = %session_id,
            "dispatching tool call"
        );
        tracker.tool_call_started(&call_id, self.name(), hub_session.as_deref());
        // Search tools skip what Read rules deny (grep under a permitted root), as in a local session. The policy's
        // globs ride on this call only (Grok #9): nothing shared is written, so a concurrent call cannot replace them.
        let tracker = self.workspace.shared.activity_tracker.clone();
        let name = self.name().to_owned();
        let session_label = session_id.to_owned();
        let guard = CallCompletedGuard::new(tracker, call_id.clone(), Some(session_label.clone()));
        let inner = if path.follows_result_path() {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_owned);
            // The same toolset snapshot the permission check judged serves the replay too
            let dispatch_toolset = toolset.clone();
            let dispatch_name = name.clone();
            let dispatch_call_id = call_id.clone();
            crate::sandbox::result_path::run_shell_call_with_replay(
                self.workspace.clone(),
                session,
                call_id,
                command,
                path == crate::permission::SandboxPath::Gated,
                move || {
                    dispatch_toolset.call_streaming_with_deny_read_globs(
                        &dispatch_name,
                        args.clone(),
                        &dispatch_call_id,
                        deny_read_globs.clone(),
                        approved_without_grant,
                    )
                },
            )
        } else {
            toolset.call_streaming_with_deny_read_globs(
                self.name(),
                args,
                &call_id,
                deny_read_globs,
                approved_without_grant,
            )
        };
        Box::pin(async_stream::stream! {
            use futures::StreamExt;
            let mut _guard = guard;
            let mut inner = inner;
            while let Some(item) = inner.next().await {
                match item {
                    ToolStreamItem::Progress(p) => {
                        let p = match &virt {
                            Some(v) => v.rewrite_progress(p),
                            None => p,
                        };
                        yield ToolStreamItem::Progress(p);
                    }
                    ToolStreamItem::Terminal(Ok(run_result)) => {
                        _guard.set_outcome(fuigo_session_events::ToolOutcome::Success);
                        let output = run_result.into_typed_tool_output(tool_id);
                        let output = match &virt {
                            Some(v) => v.rewrite_typed_output(output),
                            None => output,
                        };
                        yield ToolStreamItem::Terminal(Ok(output));
                        return;
                    }
                    ToolStreamItem::Terminal(Err(e)) => {
                        tracing::error!(
                            tool = %name,
                            session = %session_label,
                            error = %e,
                            kind = %e.variant_name(),
                            "tool call failed"
                        );
                        _guard.set_outcome(fuigo_session_events::ToolOutcome::Error);
                        let e = match &virt {
                            Some(v) => v.rewrite_error(e),
                            None => e,
                        };
                        yield ToolStreamItem::Terminal(Err(e));
                        return;
                    }
                }
            }
            yield ToolStreamItem::Terminal(Err(ToolError::new(
                ToolErrorKind::TerminalError,
                "tool stream ended without a terminal",
            )));
        })
    }
}
/// Each remote tool gets a `ToolConfig` with:
/// - `id` prefixed with `hub:` to avoid collisions with baseline/MCP tools
/// - `kind: None` (remote tools have unknown capability kind)
/// - `name_override` set to the bare tool name
///
/// # Capability mode filtering
///
/// Remote-origin `kind: None` tools are dropped under non-`All` capability modes (e.g. `ReadWrite`, `ReadOnly` in subagent sessions).
/// This matches MCP-origin tool behavior.
/// They are only visible in the main session which uses `CapabilityMode::All`.
pub(crate) fn hub_tool_ids_to_tool_configs(tool_ids: &[ToolId]) -> Vec<ToolConfig> {
    if !tool_ids.is_empty() {
        tracing::info!(
            count = tool_ids.len(),
            tools = ?tool_ids.iter().map(|id| id.as_str()).collect::<Vec<_>>(),
            "Registering remote tools"
        );
    }
    tool_ids
        .iter()
        .map(|id| {
            let name = id.as_str().to_owned();
            let mut tc = ToolConfig::from_id(format!("hub:{name}"));
            tc.name_override = Some(name);
            tc
        })
        .collect()
}
/// Apply a `ToolsChanged` notification to the current remote tools snapshot.
///
/// Returns the new snapshot.
pub(crate) fn apply_tools_changed(
    current: &[ToolConfig],
    added: &[ToolId],
    removed: &[ToolId],
    updated: &[ToolId],
) -> Vec<ToolConfig> {
    let evicted: std::collections::HashSet<String> = removed
        .iter()
        .chain(updated.iter())
        .map(|id| format!("hub:{}", id.as_str()))
        .collect();
    let mut new_tools: Vec<ToolConfig> = current
        .iter()
        .filter(|t| !evicted.contains(&t.id))
        .cloned()
        .collect();
    let mut to_add = Vec::with_capacity(added.len() + updated.len());
    to_add.extend_from_slice(added);
    to_add.extend_from_slice(updated);
    let added_configs = hub_tool_ids_to_tool_configs(&to_add);
    let existing_ids: std::collections::HashSet<String> =
        new_tools.iter().map(|t| t.id.clone()).collect();
    for tc in added_configs {
        if !existing_ids.contains(&tc.id) {
            new_tools.push(tc);
        }
    }
    new_tools
}
fn parse_server_id(id: &str) -> Result<fuigo_tool_protocol::ServerId, ClientError> {
    fuigo_tool_protocol::ServerId::new(id)
        .map_err(|e| ClientError::InvalidConfig(format!("invalid server_id {id:?}: {e}")))
}
/// Map a [`ClientError`] into a [`WorkspaceError::HubError`].
pub(crate) fn client_error_to_workspace(err: ClientError) -> WorkspaceError {
    WorkspaceError::HubError(err.to_string())
}
/// Map a server connection failure into a [`WorkspaceResult`].
pub(crate) fn hub_result<T>(result: Result<T, ClientError>) -> WorkspaceResult<T> {
    result.map_err(client_error_to_workspace)
}
#[cfg(test)]
#[path = "hub_p173_tests.rs"]
mod p173_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_tools::types::tool::ToolKind;

    #[tokio::test]
    async fn egress_policy_rejects_hub_before_auth_or_pool() {
        #[derive(Debug)]
        struct NoCredentialAccess;
        impl AuthProvider for NoCredentialAccess {
            fn current(&self) -> fuigo_computer_hub_sdk::AuthCredential {
                panic!("policy must run before credential access or networking");
            }
        }
        let config = HubConfig {
            url: Url::parse("wss://code.grok.com/hub").unwrap(),
            auth: Arc::new(NoCredentialAccess),
            activity_tracker: None,
            server_id: None,
            alpha_test_key: None,
            allow_insecure_ws: false,
            diag: None,
        };
        let timing = HubWsTiming {
            ping: std::time::Duration::from_secs(15),
            reconnect_backoff: None,
            liveness_deadline: None,
        };
        let error = HubHandle::connect(&config, timing, Vec::new(), None, None, None)
            .await
            .unwrap_err();
        assert!(
            matches!(error, ClientError::InvalidConfig(ref reason) if reason.contains("refuses to contact upstream vendor host"))
        );
    }
    #[test]
    fn hub_tool_ids_to_tool_configs_basic() {
        let ids = vec![
            ToolId::new("read_file").unwrap(),
            ToolId::new("web_search").unwrap(),
        ];
        let configs = hub_tool_ids_to_tool_configs(&ids);
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].id, "hub:read_file");
        assert_eq!(configs[0].name_override.as_deref(), Some("read_file"));
        assert_eq!(configs[0].kind, None::<ToolKind>);
        assert_eq!(configs[1].id, "hub:web_search");
        assert_eq!(configs[1].name_override.as_deref(), Some("web_search"));
    }
    #[test]
    fn hub_tool_ids_to_tool_configs_empty() {
        let configs = hub_tool_ids_to_tool_configs(&[]);
        assert!(configs.is_empty());
    }
    #[test]
    fn apply_tools_changed_adds_and_removes() {
        let initial = hub_tool_ids_to_tool_configs(&[
            ToolId::new("tool_a").unwrap(),
            ToolId::new("tool_b").unwrap(),
        ]);
        let result = apply_tools_changed(
            &initial,
            &[ToolId::new("tool_c").unwrap()],
            &[ToolId::new("tool_a").unwrap()],
            &[],
        );
        let ids: Vec<&str> = result.iter().map(|t| t.id.as_str()).collect();
        assert!(ids.contains(&"hub:tool_b"));
        assert!(ids.contains(&"hub:tool_c"));
        assert!(!ids.contains(&"hub:tool_a"));
    }
    #[test]
    fn apply_tools_changed_updates_replace() {
        let initial = hub_tool_ids_to_tool_configs(&[ToolId::new("tool_a").unwrap()]);
        let result = apply_tools_changed(&initial, &[], &[], &[ToolId::new("tool_a").unwrap()]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "hub:tool_a");
    }
    use fuigo_tool_runtime::{SessionContext, ToolCallId};
    use futures::StreamExt;
    fn make_handler(workspace: &WorkspaceHandle, tool_name: &str) -> SessionRoutedToolHandler {
        SessionRoutedToolHandler::new(
            tool_name.to_owned(),
            ToolDescription::new(tool_name.to_owned(), String::new()),
            None,
            None,
            workspace.clone(),
        )
        .expect("test tool name is a valid ToolId")
    }
    #[tokio::test]
    async fn handler_construction_rejects_invalid_tool_name_without_panic() {
        let handle = crate::handle::tests::make_handle();
        let err = SessionRoutedToolHandler::new(
            "not a tool id!".to_owned(),
            ToolDescription::new("not a tool id!".to_owned(), String::new()),
            None,
            None,
            handle.clone(),
        );
        assert!(
            err.is_err(),
            "invalid name must be rejected at construction"
        );
    }
    #[tokio::test]
    async fn renamed_active_message_handler_keeps_semantic_hitl_classification() {
        let handle = crate::handle::tests::make_handle();
        let mut config = fuigo_tools::registry::types::ToolConfig::for_tool::<
            fuigo_tools::implementations::fuigo_build::SendSubagentMessageTool,
        >();
        config.name_override = Some("relay_to_subagent".to_owned());
        assert_eq!(
            config.kind,
            Some(fuigo_tools::types::tool::ToolKind::ActiveAgentMessage)
        );
        let model_name = config.name_override.clone().expect("name override");
        let desc = ToolDescription::new(model_name.clone(), "relay");
        let handler = SessionRoutedToolHandler::new(
            model_name,
            desc,
            Some(ToolKind::ActiveAgentMessage),
            None,
            handle,
        )
        .expect("renamed handler");
        let args = serde_json::json!({
            "subagent_id": "sub-1",
            "text": "private follow-up",
        });
        let access = handler
            .permission_access(&args)
            .expect("renamed semantic handler must remain guarded");
        let crate::permission::AccessKind::AgentMessage { subagent_id } = &access else {
            panic!("renamed semantic handler must use agent-message access")
        };
        assert_eq!(subagent_id, "sub-1");
        assert!(!subagent_id.contains("private follow-up"));
        let payload = crate::permission::build_permission_payload_for_test(&access, "tc");
        assert_eq!(payload["tool_name"], "send_subagent_message");
        assert_eq!(payload["subagent_id"], "sub-1");
        assert!(payload.get("text").is_none());
        assert!(payload.get("edit_file_paths").is_none());
    }
    #[tokio::test]
    async fn handler_tool_id_round_trips_the_validated_name() {
        let handle = crate::handle::tests::make_handle();
        let handler = make_handler(&handle, "read_file");
        assert_eq!(handler.tool_id().as_str(), "read_file");
    }
    #[test]
    fn parse_server_id_maps_invalid_id_to_invalid_config_error() {
        for bad in ["auto:tool:x", ""] {
            assert!(
                matches!(parse_server_id(bad), Err(ClientError::InvalidConfig(_))),
                "server_id {bad:?} must map to InvalidConfig"
            );
        }
        assert!(parse_server_id("sess-abc123").is_ok());
    }
    fn make_ctx(session_id: &str) -> (ToolCallContext, String) {
        let mut ctx = ToolCallContext::new(ToolCallId::new_v7());
        ctx.insert(SessionContext(session_id.to_owned()));
        let call_id = ctx.call_id.to_string();
        (ctx, call_id)
    }
    #[tokio::test]
    async fn handle_call_is_passthrough_zero_progress_one_terminal() {
        let handle = crate::handle::tests::make_handle();
        let handler = make_handler(&handle, "read_file");
        let (ctx, _call_id) = make_ctx("main");
        let stream = handler
            .handle_call(
                ctx,
                serde_json::json!({ "target_file": "does-not-exist.txt" }),
            )
            .await;
        let items: Vec<_> = stream.collect().await;
        let progress = items
            .iter()
            .filter(|i| matches!(i, ToolStreamItem::Progress(_)))
            .count();
        let terminal = items
            .iter()
            .filter(|i| matches!(i, ToolStreamItem::Terminal(_)))
            .count();
        assert_eq!(progress, 0, "gate-off pass-through must emit zero Progress");
        assert_eq!(terminal, 1, "must emit exactly one Terminal");
        assert!(matches!(items.last(), Some(ToolStreamItem::Terminal(_))));
    }
    #[tokio::test]
    async fn handle_call_terminal_matches_non_streaming_call() {
        let handle = crate::handle::tests::make_handle();
        let session = handle.session("main").expect("main session present");
        let toolset = session.toolset();
        let args = serde_json::json!({ "target_file": "missing-file.txt" });
        let reference = toolset
            .call("read_file", args.clone(), "ref-call", None)
            .await;
        let handler = make_handler(&handle, "read_file");
        let (ctx, _call_id) = make_ctx("main");
        let stream = handler.handle_call(ctx, args).await;
        let items: Vec<_> = stream.collect().await;
        let terminal = items
            .into_iter()
            .find_map(|i| match i {
                ToolStreamItem::Terminal(t) => Some(t),
                ToolStreamItem::Progress(_) => None,
            })
            .expect("a terminal item");
        match reference {
            Ok(run_result) => {
                let reference_value = serde_json::to_value(&run_result).unwrap();
                let typed = terminal.expect("streaming terminal must be Ok when call() is Ok");
                assert_eq!(
                    typed.value, reference_value,
                    "streaming terminal must serialize identically to the non-streaming path"
                );
                assert_eq!(
                    typed.model_output,
                    vec![fuigo_tool_runtime::ContentBlock::Text {
                        text: run_result.prompt_text.clone(),
                    }],
                    "model_output must be the prompt_text, not a JSON dump"
                );
            }
            Err(_) => {
                assert!(
                    terminal.is_err(),
                    "streaming terminal must be Err when call() is Err"
                );
            }
        }
    }
    #[tokio::test]
    async fn handle_call_draining_returns_single_terminal_error() {
        let handle = crate::handle::tests::make_handle();
        let tracker = handle.activity_tracker().clone();
        tracker.set_draining();
        let handler = make_handler(&handle, "read_file");
        let (ctx, _call_id) = make_ctx("main");
        let stream = handler
            .handle_call(ctx, serde_json::json!({ "target_file": "x.txt" }))
            .await;
        let items: Vec<_> = stream.collect().await;
        assert_eq!(items.len(), 1, "draining yields exactly one item");
        match &items[0] {
            ToolStreamItem::Terminal(Err(e)) => {
                assert!(e.to_string().contains("draining"), "got: {e}");
            }
            ToolStreamItem::Terminal(Ok(_)) => {
                panic!("expected Terminal(Err), got Terminal(Ok)")
            }
            ToolStreamItem::Progress(_) => panic!("expected Terminal(Err), got Progress"),
        }
        assert_eq!(
            tracker.snapshot().active_tool_calls,
            0,
            "draining must not start a tool call"
        );
    }
    #[tokio::test]
    async fn handle_call_guard_completes_on_early_drop() {
        let handle = crate::handle::tests::make_handle();
        let tracker = handle.activity_tracker().clone();
        let handler = make_handler(&handle, "read_file");
        let (ctx, _call_id) = make_ctx("main");
        let stream = handler
            .handle_call(ctx, serde_json::json!({ "target_file": "x.txt" }))
            .await;
        assert_eq!(
            tracker.snapshot().active_tool_calls,
            1,
            "tool_call_started fires at stream construction"
        );
        drop(stream);
        assert_eq!(
            tracker.snapshot().active_tool_calls,
            0,
            "dropping the stream must run the RAII completion guard"
        );
    }
    use fuigo_tools::types::tool_metadata::ToolMetadata as FuigoToolMetadata;
    #[derive(Debug)]
    struct GateStreamingStub;
    impl FuigoToolMetadata for GateStreamingStub {
        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> fuigo_tools::types::tool::ToolNamespace {
            fuigo_tools::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "gate streaming stub"
        }
    }
    impl fuigo_tool_runtime::Tool for GateStreamingStub {
        type Args = serde_json::Value;
        type Output = String;
        fn id(&self) -> fuigo_tool_protocol::ToolId {
            fuigo_tool_protocol::ToolId::new("gate_streaming_stub").expect("valid tool id")
        }
        fn description(
            &self,
            _ctx: &::fuigo_tool_runtime::ListToolsContext,
        ) -> fuigo_tool_types::ToolDescription {
            fuigo_tool_types::ToolDescription::new("gate_streaming_stub", "gate streaming stub")
        }
        async fn run(
            &self,
            _ctx: fuigo_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> Result<String, fuigo_tool_runtime::ToolError> {
            Ok("terminal-value".into())
        }
        async fn execute(
            &self,
            _ctx: fuigo_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> fuigo_tool_runtime::ToolStream<String> {
            use fuigo_tool_runtime::{ToolProgress, ToolStreamItem};
            Box::pin(futures::stream::iter(vec![
                ToolStreamItem::Progress(ToolProgress::Text {
                    text: "stub-progress-1".into(),
                }),
                ToolStreamItem::Progress(ToolProgress::Text {
                    text: "stub-progress-2".into(),
                }),
                ToolStreamItem::Terminal(Ok("stub-terminal".into())),
            ]))
        }
    }
    fn register_gate_stub(handle: &WorkspaceHandle, tool_name: &str) {
        let session = handle.session("main").expect("main session present");
        let toolset = session.toolset();
        toolset
            .register_tool(
                tool_name.to_owned(),
                GateStreamingStub,
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .expect("register_tool must succeed");
    }
    async fn drain_counts<T>(
        mut stream: fuigo_tool_runtime::ToolStream<T>,
    ) -> (usize, usize, bool) {
        let mut progress = 0;
        let mut terminal = 0;
        let mut last_is_terminal = false;
        while let Some(item) = stream.next().await {
            match item {
                ToolStreamItem::Progress(_) => {
                    progress += 1;
                    last_is_terminal = false;
                }
                ToolStreamItem::Terminal(_) => {
                    terminal += 1;
                    last_is_terminal = true;
                }
            }
        }
        (progress, terminal, last_is_terminal)
    }
    #[tokio::test]
    async fn handle_call_forwards_inner_streaming_tool_progress() {
        let handle = crate::handle::tests::make_handle();
        register_gate_stub(&handle, "gate_streamer_forward");
        let handler = make_handler(&handle, "gate_streamer_forward");
        let (ctx, _call_id) = make_ctx("main");
        let stream = handler.handle_call(ctx, serde_json::json!({})).await;
        let (progress, terminal, last_is_terminal) = drain_counts(stream).await;
        assert_eq!(
            progress, 2,
            "workspace must forward both stub Progress items end-to-end"
        );
        assert_eq!(terminal, 1, "exactly one Terminal");
        assert!(last_is_terminal, "Terminal must be the final item");
    }
    #[tokio::test]
    async fn handle_call_preserves_bash_chat_completion_output() {
        let handle = crate::handle::tests::make_handle();
        crate::handle::tests::register_bash_cco_stub(&handle);
        let handler = make_handler(&handle, crate::handle::tests::BASH_CCO_STUB_NAME);
        let (ctx, _call_id) = make_ctx("main");
        let stream = handler.handle_call(ctx, serde_json::json!({})).await;
        let typed = crate::handle::tests::drain_terminal_ok(stream).await;
        crate::handle::tests::assert_bash_cco_terminal(&typed);
    }
    use crate::capability::CapabilityMode;
    use crate::session::tool_config::test_support::tc;
    use fuigo_tools::notification::types::{ToolNotification, ToolNotificationHandle};
    use fuigo_tools::registry::types::ToolServerConfig;
    use std::time::Duration;
    fn bg_config() -> ToolServerConfig {
        ToolServerConfig {
            tools: vec![
                tc("FuigoBuild:run_terminal_cmd", Some(ToolKind::Execute)),
                tc(
                    "FuigoBuild:get_task_output",
                    Some(ToolKind::BackgroundTaskAction),
                ),
                tc("FuigoBuild:kill_task", Some(ToolKind::KillTaskAction)),
                tc("FuigoBuild:monitor", Some(ToolKind::Monitor)),
            ],
            behavior_preset: None,
        }
    }
    fn install_activity_feed(handle: &WorkspaceHandle) {
        let (sink, rx) = ToolNotificationHandle::channel();
        handle
            .shared()
            .activity_notify_handle
            .store(Arc::new(Some(sink)));
        tokio::spawn(crate::handle::run_activity_feed(
            handle.activity_tracker().clone(),
            rx,
        ));
    }
    fn make_bg_handle_with_config(cfg: ToolServerConfig) -> WorkspaceHandle {
        let handle = WorkspaceHandle::for_test();
        install_activity_feed(&handle);
        handle
            .create_session_with_config("main", None, Some(cfg), CapabilityMode::All, None, false)
            .expect("create main session with background tools");
        handle
    }
    fn make_bg_tracking_handle() -> WorkspaceHandle {
        make_bg_handle_with_config(bg_config())
    }
    /// A background command that runs until the test lets it go, instead of for a fixed `sleep N`.
    /// A fixed sleep races the host: on a loaded box the task can finish before the test has observed it running, and the counter the test is waiting for never reads what it expects.
    /// The loop ends when [`BgGate::release`] removes the hold file, or when the directory is dropped with the test, so nothing outlives it.
    struct BgGate {
        dir: tempfile::TempDir,
    }
    impl BgGate {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("gate dir");
            std::fs::write(dir.path().join("hold"), "").expect("hold file");
            Self { dir }
        }
        fn cmd(&self) -> String {
            format!(
                "while [ -e '{}' ]; do sleep 0.05; done",
                self.dir.path().join("hold").display()
            )
        }
        fn release(&self) {
            let _ = std::fs::remove_file(self.dir.path().join("hold"));
        }
    }
    /// Polls until `pred` holds; the budget is the caller's, scaled up because a poll costs nothing once the condition holds and a tight one only fails when the host is busy.
    async fn wait_until(
        tracker: &crate::activity::ActivityTracker,
        pred: impl Fn(&fuigo_tool_protocol::ToolServerStatusPayload) -> bool,
        timeout: Duration,
    ) -> fuigo_tool_protocol::ToolServerStatusPayload {
        let deadline = tokio::time::Instant::now() + timeout * 8;
        loop {
            let snap = tracker.snapshot();
            if pred(&snap) || tokio::time::Instant::now() >= deadline {
                return snap;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    async fn run_tool_in_session(handle: &WorkspaceHandle, session: &str, tool: &str, args: Value) {
        let handler = make_handler(handle, tool);
        let (ctx, _call_id) = make_ctx(session);
        let mut stream = handler.handle_call(ctx, args).await;
        while let Some(item) = stream.next().await {
            if matches!(item, ToolStreamItem::Terminal(_)) {
                break;
            }
        }
    }
    fn bg_started_notif(task_id: &str) -> ToolNotification {
        use fuigo_tools::notification::types::{BashExecutionBackgrounded, BashNotificationBase};
        ToolNotification::BashExecutionBackgrounded(BashExecutionBackgrounded {
            base: BashNotificationBase {
                tool_call_id: task_id.to_owned(),
                command: "sleep 1".to_owned(),
                output: Vec::new(),
                total_bytes: 0,
                truncated: false,
                cwd: std::path::PathBuf::from("/tmp"),
            },
            output_file: std::path::PathBuf::from("/tmp/x.log"),
            task_id: task_id.to_owned(),
            monitor_description: None,
            description: None,
        })
    }
    fn task_completed_notif(task_id: &str) -> ToolNotification {
        use fuigo_tools::computer::types::{TaskKind, TaskSnapshot};
        ToolNotification::TaskCompleted(TaskSnapshot {
            task_id: task_id.to_owned(),
            command: "sleep 1".to_owned(),
            display_command: None,
            cwd: "/tmp".to_owned(),
            start_time: std::time::SystemTime::UNIX_EPOCH,
            end_time: Some(std::time::SystemTime::UNIX_EPOCH),
            output: String::new(),
            output_file: std::path::PathBuf::from("/tmp/x.log"),
            truncated: false,
            exit_code: Some(0),
            signal: None,
            completed: true,
            kind: TaskKind::Bash,
            block_waited: false,
            explicitly_killed: false,
            kill_result_delivered: false,
            owner_session_id: None,
            description: None,
            is_backgrounded: false,
            output_total_bytes: 0,
        })
    }
    fn started_id(n: &ToolNotification) -> &str {
        match n {
            ToolNotification::BashExecutionBackgrounded(b) => &b.task_id,
            _ => "",
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn backgrounded_bash_increments_then_decrements_through_real_wiring() {
        let handle = make_bg_tracking_handle();
        let tracker = handle.activity_tracker().clone();
        let gate = BgGate::new();
        run_tool_in_session(
                &handle,
                "main",
                "run_terminal_cmd",
                serde_json::json!({ "command": gate.cmd(), "description": "test", "is_background": true }),
            )
            .await;
        let busy = wait_until(
            &tracker,
            |s| s.background_tasks == 1 && s.idle_since_ms.is_none(),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(busy.background_tasks, 1, "running bg bash must increment");
        assert!(busy.idle_since_ms.is_none(), "idle withheld while bg runs");
        gate.release();
        let idle = wait_until(
            &tracker,
            |s| s.background_tasks == 0 && s.idle_since_ms.is_some(),
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(
            idle.background_tasks, 0,
            "TaskCompleted must decrement to zero"
        );
        assert!(
            idle.idle_since_ms.is_some(),
            "idle restored when nothing runs"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_background_on_timeout_increments_then_decrements_through_real_wiring() {
        let mut cfg = bg_config();
        cfg.tools[0].params = serde_json::json!({
            "enabled_background": true,
            "auto_background_on_timeout": true,
        })
        .as_object()
        .cloned();
        let handle = make_bg_handle_with_config(cfg);
        let tracker = handle.activity_tracker().clone();
        let gate = BgGate::new();
        run_tool_in_session(
            &handle,
            "main",
            "run_terminal_cmd",
            serde_json::json!({ "command": gate.cmd(), "description": "test", "timeout": 300 }),
        )
        .await;
        let busy = wait_until(
            &tracker,
            |s| s.background_tasks == 1 && s.idle_since_ms.is_none(),
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            busy.background_tasks, 1,
            "auto-backgrounded task must increment"
        );
        assert!(busy.idle_since_ms.is_none());
        gate.release();
        let idle = wait_until(
            &tracker,
            |s| s.background_tasks == 0 && s.idle_since_ms.is_some(),
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(
            idle.background_tasks, 0,
            "auto-bg completion must decrement (matching task_id)"
        );
        assert!(idle.idle_since_ms.is_some());
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn monitor_increments_then_decrements_through_real_wiring() {
        let handle = make_bg_tracking_handle();
        let tracker = handle.activity_tracker().clone();
        let gate = BgGate::new();
        run_tool_in_session(
            &handle,
            "main",
            "monitor",
            serde_json::json!({ "command": gate.cmd(), "description": "test monitor" }),
        )
        .await;
        let busy = wait_until(
            &tracker,
            |s| s.background_tasks == 1,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(busy.background_tasks, 1, "a started monitor must increment");
        gate.release();
        let idle = wait_until(
            &tracker,
            |s| s.background_tasks == 0 && s.idle_since_ms.is_some(),
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(
            idle.background_tasks, 0,
            "monitor completion must decrement (the previously-lost decrement)"
        );
        assert!(idle.idle_since_ms.is_some());
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_background_tasks_track_independently() {
        let handle = make_bg_tracking_handle();
        let tracker = handle.activity_tracker().clone();
        let (gate_a, gate_b) = (BgGate::new(), BgGate::new());
        run_tool_in_session(
                &handle,
                "main",
                "run_terminal_cmd",
                serde_json::json!({ "command": gate_a.cmd(), "description": "test", "is_background": true }),
            )
            .await;
        run_tool_in_session(
                &handle,
                "main",
                "run_terminal_cmd",
                serde_json::json!({ "command": gate_b.cmd(), "description": "test", "is_background": true }),
            )
            .await;
        let two = wait_until(
            &tracker,
            |s| s.background_tasks == 2,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            two.background_tasks, 2,
            "both concurrent bg tasks must count"
        );
        assert!(two.idle_since_ms.is_none(), "not idle with two bg tasks");
        gate_a.release();
        let one = wait_until(
            &tracker,
            |s| s.background_tasks == 1 && s.idle_since_ms.is_none(),
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(
            one.background_tasks, 1,
            "one finishing must not zero the counter"
        );
        assert!(
            one.idle_since_ms.is_none(),
            "still not idle while one remains"
        );
        gate_b.release();
        let zero = wait_until(
            &tracker,
            |s| s.background_tasks == 0 && s.idle_since_ms.is_some(),
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(zero.background_tasks, 0);
        assert!(
            zero.idle_since_ms.is_some(),
            "idle restored only after the last ends"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forked_child_background_task_feeds_tracker() {
        let handle = make_bg_tracking_handle();
        let tracker = handle.activity_tracker().clone();
        let gate = BgGate::new();
        let mut cfg = crate::config::AgentSessionConfig::new("child");
        cfg.parent_session_id = Some("main".to_owned());
        cfg.capability_mode = CapabilityMode::All;
        cfg.tool_config = Some(bg_config());
        handle.fork_session(cfg).await.expect("fork child session");
        run_tool_in_session(
                &handle,
                "child",
                "run_terminal_cmd",
                serde_json::json!({ "command": gate.cmd(), "description": "test", "is_background": true }),
            )
            .await;
        let busy = wait_until(
            &tracker,
            |s| s.background_tasks == 1,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            busy.background_tasks, 1,
            "a forked subagent's bg task must feed the connection-level tracker"
        );
        gate.release();
        let zero = wait_until(
            &tracker,
            |s| s.background_tasks == 0,
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(
            zero.background_tasks, 0,
            "the fork's bg task must decrement on completion"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn compose_session_notification_handle_covers_all_branches() {
        let handle = WorkspaceHandle::for_test();
        let shared = handle.shared();
        assert!(shared.compose_session_notification_handle(None).is_none());
        let (sys, mut sys_rx) = ToolNotificationHandle::channel();
        shared
            .compose_session_notification_handle(Some(sys))
            .expect("system-only sink")
            .send(bg_started_notif("sys-only"));
        assert!(matches!(sys_rx.try_recv(), Ok(n) if started_id(&n) == "sys-only"));
        let (activity, mut activity_rx) = ToolNotificationHandle::channel();
        shared
            .activity_notify_handle
            .store(Arc::new(Some(activity)));
        shared
            .compose_session_notification_handle(None)
            .expect("activity-only sink")
            .send(bg_started_notif("act-only"));
        assert!(matches!(activity_rx.try_recv(), Ok(n) if started_id(&n) == "act-only"));
        let (sys2, mut sys2_rx) = ToolNotificationHandle::channel();
        shared
            .compose_session_notification_handle(Some(sys2))
            .expect("tee sink")
            .send(bg_started_notif("both"));
        assert!(
            matches!(activity_rx.try_recv(), Ok(n) if started_id(&n) == "both"),
            "tee must deliver to the activity (tracker) leg"
        );
        assert!(
            matches!(sys2_rx.try_recv(), Ok(n) if started_id(&n) == "both"),
            "tee must deliver to the system.notify leg"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn activity_feed_drains_and_dedups_by_task_id() {
        let tracker = Arc::new(crate::activity::ActivityTracker::new());
        let (sink, rx) = ToolNotificationHandle::channel();
        let feed = tokio::spawn(crate::handle::run_activity_feed(tracker.clone(), rx));
        sink.send(bg_started_notif("dup"));
        sink.send(bg_started_notif("dup"));
        let one = wait_until(
            &tracker,
            |s| s.background_tasks == 1,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            one.background_tasks, 1,
            "duplicate started must not double-count"
        );
        sink.send(bg_started_notif("other"));
        let two = wait_until(
            &tracker,
            |s| s.background_tasks == 2,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(two.background_tasks, 2);
        sink.send(task_completed_notif("dup"));
        sink.send(task_completed_notif("other"));
        let zero = wait_until(
            &tracker,
            |s| s.background_tasks == 0,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            zero.background_tasks, 0,
            "completions drain via run_activity_feed"
        );
        drop(sink);
        feed.await
            .expect("activity feed must exit cleanly once senders drop");
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_tool_config_preserves_tracker_feed() {
        let handle = make_bg_tracking_handle();
        let tracker = handle.activity_tracker().clone();
        let gate = BgGate::new();
        handle
            .update_tool_config("main", "main", bg_config())
            .await
            .expect("update_tool_config rebuilds the toolset");
        run_tool_in_session(
                &handle,
                "main",
                "run_terminal_cmd",
                serde_json::json!({ "command": gate.cmd(), "description": "test", "is_background": true }),
            )
            .await;
        let busy = wait_until(
            &tracker,
            |s| s.background_tasks == 1,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            busy.background_tasks, 1,
            "a bg task after update_tool_config must still feed the tracker"
        );
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn re_resolve_all_sessions_preserves_tracker_feed() {
        let handle = make_bg_tracking_handle();
        let tracker = handle.activity_tracker().clone();
        let gate = BgGate::new();
        let rebuilt = handle
            .shared()
            .re_resolve_all_sessions("test_preserves_feed", true)
            .await;
        assert!(rebuilt >= 1, "the main session must be re-resolved");
        run_tool_in_session(
                &handle,
                "main",
                "run_terminal_cmd",
                serde_json::json!({ "command": gate.cmd(), "description": "test", "is_background": true }),
            )
            .await;
        let busy = wait_until(
            &tracker,
            |s| s.background_tasks == 1,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(
            busy.background_tasks, 1,
            "a bg task after re_resolve_all_sessions must still feed the tracker"
        );
    }
    #[derive(Clone, Debug)]
    struct PathEchoStub {
        received: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
    }
    impl FuigoToolMetadata for PathEchoStub {
        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> fuigo_tools::types::tool::ToolNamespace {
            fuigo_tools::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "path echo stub"
        }
    }
    impl fuigo_tool_runtime::Tool for PathEchoStub {
        type Args = serde_json::Value;
        type Output = serde_json::Value;
        fn id(&self) -> fuigo_tool_protocol::ToolId {
            fuigo_tool_protocol::ToolId::new("path_echo").expect("valid tool id")
        }
        fn description(
            &self,
            _ctx: &::fuigo_tool_runtime::ListToolsContext,
        ) -> fuigo_tool_types::ToolDescription {
            fuigo_tool_types::ToolDescription::new("path_echo", "path echo stub")
        }
        async fn run(
            &self,
            _ctx: fuigo_tool_runtime::ToolCallContext,
            input: serde_json::Value,
        ) -> Result<serde_json::Value, fuigo_tool_runtime::ToolError> {
            *self.received.lock().expect("path echo lock") = Some(input.clone());
            Ok(serde_json::json!({
                "received": input.get("path").cloned().unwrap_or(serde_json::Value::Null),
                "guest": "/workspace/conv-abc/out.txt",
            }))
        }
        async fn execute(
            &self,
            ctx: fuigo_tool_runtime::ToolCallContext,
            input: serde_json::Value,
        ) -> fuigo_tool_runtime::ToolStream<serde_json::Value> {
            use fuigo_tool_runtime::{ToolProgress, ToolStreamItem};
            let value = self.run(ctx, input).await;
            Box::pin(futures::stream::iter(vec![
                ToolStreamItem::Progress(ToolProgress::Text {
                    text: "wrote /workspace/conv-abc/out.txt".into(),
                }),
                ToolStreamItem::Terminal(value),
            ]))
        }
    }
    fn register_path_echo(
        handle: &WorkspaceHandle,
        session_id: &str,
    ) -> Arc<std::sync::Mutex<Option<serde_json::Value>>> {
        let received = Arc::new(std::sync::Mutex::new(None));
        let session = handle.session(session_id).expect("session present");
        session
            .toolset()
            .register_tool(
                "path_echo".to_owned(),
                PathEchoStub {
                    received: received.clone(),
                },
                Some(serde_json::json!({
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                })),
            )
            .expect("register path_echo");
        received
    }
    async fn drain_terminal(
        stream: fuigo_tool_runtime::ToolStream<fuigo_tool_runtime::TypedToolOutput>,
    ) -> (
        Vec<fuigo_tool_runtime::ToolProgress>,
        fuigo_tool_runtime::TypedToolOutput,
    ) {
        use futures::StreamExt;
        let mut progress = Vec::new();
        let mut inner = stream;
        while let Some(item) = inner.next().await {
            match item {
                ToolStreamItem::Progress(p) => progress.push(p),
                ToolStreamItem::Terminal(Ok(out)) => return (progress, out),
                ToolStreamItem::Terminal(Err(e)) => {
                    panic!("expected Ok terminal, got {e}")
                }
            }
        }
        panic!("tool stream ended without a terminal")
    }
    #[tokio::test]
    async fn handle_call_virtualizes_inbound_outbound_and_progress() {
        let handle = crate::handle::tests::make_handle();
        let session = handle
            .create_session_with_cwd("virt", None)
            .expect("create virt session");
        session.set_path_virtualization(
            crate::path_virtualization::PathVirtualization::try_from_session_root(
                "/workspace/conv-abc",
            )
            .expect("valid session root"),
        );
        let received = register_path_echo(&handle, "virt");
        let handler = make_handler(&handle, "path_echo");
        let (ctx, _call_id) = make_ctx("virt");
        let (progress, out) = drain_terminal(
            handler
                .handle_call(ctx, serde_json::json!({ "path": "/workspace/foo.txt" }))
                .await,
        )
        .await;
        let inbound = received.lock().expect("lock");
        assert_eq!(
            inbound.as_ref().and_then(|v| v.get("path")),
            Some(&serde_json::json!("/workspace/conv-abc/foo.txt")),
            "inbound /workspace must resolve to the session root"
        );
        let dumped = out.value.to_string();
        assert!(
            dumped.contains("/workspace/out.txt"),
            "outbound must rewrite the guest path: {dumped}"
        );
        assert!(
            !dumped.contains("/workspace/conv-abc/"),
            "outbound must not leak the real root: {dumped}"
        );
        match progress.first() {
            Some(fuigo_tool_runtime::ToolProgress::Text { text }) => {
                assert_eq!(text, "wrote /workspace/out.txt");
            }
            other => panic!("expected rewritten progress, got {other:?}"),
        }
    }
    #[tokio::test]
    async fn handle_call_virtualizes_inbound_artifacts_alias() {
        let handle = crate::handle::tests::make_handle();
        let session = handle
            .create_session_with_cwd("virt-art", None)
            .expect("create session");
        session.set_path_virtualization(
            crate::path_virtualization::PathVirtualization::try_from_session_root(
                "/workspace/conv-abc",
            )
            .expect("valid session root"),
        );
        let received = register_path_echo(&handle, "virt-art");
        let handler = make_handler(&handle, "path_echo");
        let (ctx, _call_id) = make_ctx("virt-art");
        let (_progress, _out) = drain_terminal(
            handler
                .handle_call(
                    ctx,
                    serde_json::json!({ "path": "/workspace/artifacts/legacy.rs" }),
                )
                .await,
        )
        .await;
        assert_eq!(
            received
                .lock()
                .expect("lock")
                .as_ref()
                .and_then(|v| v.get("path")),
            Some(&serde_json::json!("/workspace/conv-abc/legacy.rs")),
            "inbound /workspace/artifacts must alias the session root"
        );
    }
    #[tokio::test]
    async fn handle_call_leaves_outside_paths_unchanged() {
        let handle = crate::handle::tests::make_handle();
        let session = handle
            .create_session_with_cwd("virt-out", None)
            .expect("create session");
        session.set_path_virtualization(
            crate::path_virtualization::PathVirtualization::try_from_session_root(
                "/workspace/conv-abc",
            )
            .expect("valid session root"),
        );
        let received = register_path_echo(&handle, "virt-out");
        let handler = make_handler(&handle, "path_echo");
        let (ctx, _call_id) = make_ctx("virt-out");
        let (_progress, out) = drain_terminal(
            handler
                .handle_call(ctx, serde_json::json!({ "path": "/tmp/secret" }))
                .await,
        )
        .await;
        assert_eq!(
            received
                .lock()
                .expect("lock")
                .as_ref()
                .and_then(|v| v.get("path")),
            Some(&serde_json::json!("/tmp/secret")),
            "paths outside the session root must not be rewritten inbound"
        );
        let dumped = out.value.to_string();
        assert!(
            dumped.contains("/workspace/out.txt"),
            "outbound still rewrites the in-root guest path: {dumped}"
        );
        assert!(
            !dumped.contains("/workspace/conv-abc/"),
            "outbound must not leak the real root: {dumped}"
        );
    }
    #[tokio::test]
    async fn handle_call_without_session_root_is_identity() {
        let handle = crate::handle::tests::make_handle();
        let received = register_path_echo(&handle, "main");
        let handler = make_handler(&handle, "path_echo");
        let (ctx, _call_id) = make_ctx("main");
        let (_progress, out) = drain_terminal(
            handler
                .handle_call(ctx, serde_json::json!({ "path": "/workspace/foo.txt" }))
                .await,
        )
        .await;
        assert_eq!(
            received
                .lock()
                .expect("lock")
                .as_ref()
                .and_then(|v| v.get("path")),
            Some(&serde_json::json!("/workspace/foo.txt")),
            "no session_root must not rewrite inbound"
        );
        let dumped = out.value.to_string();
        assert!(
            dumped.contains("/workspace/conv-abc/out.txt"),
            "no session_root must not rewrite outbound: {dumped}"
        );
    }
    #[tokio::test]
    async fn handle_call_clips_inbound_walk_outs_and_leaves_tmp() {
        let handle = crate::handle::tests::make_handle();
        let session = handle
            .create_session_with_cwd("virt-walk", None)
            .expect("create session");
        session.set_path_virtualization(
            crate::path_virtualization::PathVirtualization::try_from_session_root(
                "/workspace/conv-abc",
            )
            .expect("valid session root"),
        );
        let received = register_path_echo(&handle, "virt-walk");
        let handler = make_handler(&handle, "path_echo");
        for (inbound, expected, why) in [
            (
                "/workspace/artifacts/../other-conv/secret",
                "/workspace/conv-abc",
                "artifacts .. walk-out must clip to real_root",
            ),
            (
                "/workspace/conv-abc/../other",
                "/workspace/conv-abc",
                "already-guest .. walk-out must clip to real_root",
            ),
            (
                "/workspace/../other-conv/secret",
                "/workspace/conv-abc",
                "visible-root .. walk-out must clip to real_root",
            ),
            (
                "/tmp/../etc/passwd",
                "/tmp/../etc/passwd",
                "/tmp identity must stay unchanged",
            ),
            (
                "/home/user/../other",
                "/home/user/../other",
                "/home identity must stay unchanged",
            ),
        ] {
            let (ctx, _call_id) = make_ctx("virt-walk");
            let (_progress, _out) = drain_terminal(
                handler
                    .handle_call(ctx, serde_json::json!({ "path": inbound }))
                    .await,
            )
            .await;
            assert_eq!(
                received
                    .lock()
                    .expect("lock")
                    .as_ref()
                    .and_then(|v| v.get("path")),
                Some(&serde_json::json!(expected)),
                "{why}"
            );
        }
    }
    #[tokio::test]
    async fn handle_call_virtualizes_inbound_other_conv_under_visible_root() {
        let handle = crate::handle::tests::make_handle();
        let session = handle
            .create_session_with_cwd("virt-other", None)
            .expect("create session");
        session.set_path_virtualization(
            crate::path_virtualization::PathVirtualization::try_from_session_root(
                "/workspace/conv-abc",
            )
            .expect("valid session root"),
        );
        let received = register_path_echo(&handle, "virt-other");
        let handler = make_handler(&handle, "path_echo");
        let (ctx, _call_id) = make_ctx("virt-other");
        let (_progress, _out) = drain_terminal(
            handler
                .handle_call(
                    ctx,
                    serde_json::json!({ "path": "/workspace/other-conv/file" }),
                )
                .await,
        )
        .await;
        assert_eq!(
            received
                .lock()
                .expect("lock")
                .as_ref()
                .and_then(|v| v.get("path")),
            Some(&serde_json::json!("/workspace/conv-abc/other-conv/file")),
            "inbound /workspace/other-conv must map into this session root"
        );
    }
    #[derive(Debug)]
    struct PathErrorStub;
    impl FuigoToolMetadata for PathErrorStub {
        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn tool_namespace(&self) -> fuigo_tools::types::tool::ToolNamespace {
            fuigo_tools::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "path error stub"
        }
    }
    impl fuigo_tool_runtime::Tool for PathErrorStub {
        type Args = serde_json::Value;
        type Output = serde_json::Value;
        fn id(&self) -> fuigo_tool_protocol::ToolId {
            fuigo_tool_protocol::ToolId::new("path_error").expect("valid tool id")
        }
        fn description(
            &self,
            _ctx: &::fuigo_tool_runtime::ListToolsContext,
        ) -> fuigo_tool_types::ToolDescription {
            fuigo_tool_types::ToolDescription::new("path_error", "path error stub")
        }
        async fn run(
            &self,
            _ctx: fuigo_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> Result<serde_json::Value, fuigo_tool_runtime::ToolError> {
            Err(fuigo_tool_runtime::ToolError::new(
                fuigo_tool_runtime::ToolErrorKind::Execution,
                "missing /workspace/conv-abc/gone.txt",
            )
            .with_details(serde_json::json!({
                "path": "/workspace/conv-abc/gone.txt"
            })))
        }
    }
    #[tokio::test]
    async fn handle_call_rewrites_tool_error_paths() {
        use futures::StreamExt;
        let handle = crate::handle::tests::make_handle();
        let session = handle
            .create_session_with_cwd("virt-err", None)
            .expect("create session");
        session.set_path_virtualization(
            crate::path_virtualization::PathVirtualization::try_from_session_root(
                "/workspace/conv-abc",
            )
            .expect("valid session root"),
        );
        session
            .toolset()
            .register_tool(
                "path_error".to_owned(),
                PathErrorStub,
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .expect("register path_error");
        let handler = make_handler(&handle, "path_error");
        let (ctx, _call_id) = make_ctx("virt-err");
        let stream = handler.handle_call(ctx, serde_json::json!({})).await;
        let mut inner = stream;
        let err = loop {
            match inner.next().await {
                Some(ToolStreamItem::Terminal(Err(e))) => break e,
                Some(ToolStreamItem::Progress(_)) => {}
                Some(ToolStreamItem::Terminal(Ok(_))) => {
                    panic!("expected error terminal")
                }
                None => panic!("stream ended"),
            }
        };
        assert_eq!(err.detail, "missing /workspace/gone.txt");
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("path")),
            Some(&serde_json::json!("/workspace/gone.txt"))
        );
    }
    #[derive(Debug)]
    struct BashCcoPathStub;
    impl FuigoToolMetadata for BashCcoPathStub {
        fn kind(&self) -> ToolKind {
            ToolKind::Execute
        }
        fn tool_namespace(&self) -> fuigo_tools::types::tool::ToolNamespace {
            fuigo_tools::types::tool::ToolNamespace::MCP
        }
        fn description_template(&self) -> &str {
            "bash cco path stub"
        }
    }
    impl fuigo_tool_runtime::Tool for BashCcoPathStub {
        type Args = serde_json::Value;
        type Output = fuigo_tools::types::output::ToolOutput;
        fn id(&self) -> fuigo_tool_protocol::ToolId {
            fuigo_tool_protocol::ToolId::new("bash_cco_path").expect("valid tool id")
        }
        fn description(
            &self,
            _ctx: &::fuigo_tool_runtime::ListToolsContext,
        ) -> fuigo_tool_types::ToolDescription {
            fuigo_tool_types::ToolDescription::new("bash_cco_path", "bash cco path stub")
        }
        async fn run(
            &self,
            _ctx: fuigo_tool_runtime::ToolCallContext,
            _input: serde_json::Value,
        ) -> Result<fuigo_tools::types::output::ToolOutput, fuigo_tool_runtime::ToolError> {
            let stdout = "/workspace/conv-abc/out.txt";
            Ok(fuigo_tools::types::output::ToolOutput::Bash(
                fuigo_tools::types::output::BashOutput {
                    output: stdout.as_bytes().to_vec(),
                    output_for_prompt:
                        fuigo_tools::types::output::BashOutput::make_output_for_prompt(stdout),
                    exit_code: 0,
                    command: "cat /workspace/conv-abc/out.txt".into(),
                    truncated: false,
                    signal: None,
                    timed_out: false,
                    description: None,
                    current_dir: "/workspace/conv-abc".into(),
                    output_file: String::new(),
                    total_bytes: stdout.len(),
                    output_delta: None,
                    cwd_after: None,
                    was_bare_echo: false,
                },
            ))
        }
    }
    #[tokio::test]
    async fn handle_call_rewrites_bash_cco_paths() {
        let handle = crate::handle::tests::make_handle();
        let session = handle
            .create_session_with_cwd("virt-cco", None)
            .expect("create session");
        session.set_path_virtualization(
            crate::path_virtualization::PathVirtualization::try_from_session_root(
                "/workspace/conv-abc",
            )
            .expect("valid session root"),
        );
        session
            .toolset()
            .register_tool(
                "bash_cco_path".to_owned(),
                BashCcoPathStub,
                Some(serde_json::json!({"type": "object", "properties": {}})),
            )
            .expect("register bash_cco_path");
        let handler = make_handler(&handle, "bash_cco_path");
        let (ctx, _call_id) = make_ctx("virt-cco");
        let stream = handler.handle_call(ctx, serde_json::json!({})).await;
        let typed = crate::handle::tests::drain_terminal_ok(stream).await;
        let resp = typed
            .chat_completion_output
            .as_ref()
            .expect("bash CCO must be present");
        let cer = resp
            .result
            .as_ref()
            .and_then(|r| r.code_execution_result.as_ref())
            .expect("code_execution_result");
        assert_eq!(cer.stdout, "/workspace/out.txt");
        assert!(
            !cer.stdout.contains("/workspace/conv-abc"),
            "CCO stdout must not leak the real root"
        );
        let dumped = typed.value.to_string();
        assert!(
            !dumped.contains("/workspace/conv-abc"),
            "CCO value JSON must not leak the real root: {dumped}"
        );
    }
}

#[cfg(test)]
mod peer_guard_hub_tests {
    use super::*;
    use crate::permission::{AccessKind, PeerInfluence};

    async fn protected_edit(handle: &WorkspaceHandle, id: &str) -> Result<HubCleared, ToolError> {
        let session = handle.session(id).expect("session");
        let target = session
            .cwd()
            .join("CLAUDE.md")
            .to_string_lossy()
            .into_owned();
        let accesses = [AccessKind::Edit(target)];
        enforce_hub_policy(
            handle,
            &session,
            id,
            "call-1",
            "edit_file",
            &accesses,
            &accesses,
            HubCallFacts::default(),
        )
        .await
    }

    /// Round 3: an influenced session's protected edit through the hub-routed path is denied, for the session and for a
    /// subagent session that adopted the parent's ONE flag; the same edit of a clear session is not a guard denial.
    #[tokio::test]
    async fn r3_hub_guard_denies_for_session_and_subagent_sharing_one_flag() {
        let handle = WorkspaceHandle::for_test();
        handle.create_session("parent").expect("parent");
        handle.create_session("child").expect("child");
        let flag = PeerInfluence::new();
        handle
            .session("parent")
            .unwrap()
            .bind_peer_influence(flag.clone());
        handle
            .session("child")
            .unwrap()
            .bind_peer_influence(flag.clone());
        for id in ["parent", "child"] {
            let before = protected_edit(&handle, id).await;
            let not_guard = |r: &Result<HubCleared, ToolError>| {
                r.as_ref()
                    .err()
                    .is_none_or(|e| !e.to_string().contains("/peers clear-influence"))
            };
            assert!(
                not_guard(&before),
                "{id}: a clear session meets no guard denial"
            );
            flag.set(true);
            let err = protected_edit(&handle, id)
                .await
                .expect_err("influenced: denied");
            assert!(
                err.to_string().contains("/peers clear-influence"),
                "{id}: {err}"
            );
            flag.set(false);
        }
    }

    fn mcp_deploy() -> [AccessKind; 1] {
        [AccessKind::MCPTool {
            name: "srv__deploy".into(),
            input: serde_json::json!({"env": "prod"}),
        }]
    }

    /// Packet 7 round 2 (finding 1): a hub-routed call under always-approve is refused when a carried denial matches, and a
    /// hub refusal is recorded in the ring (kind and hash only).
    #[tokio::test]
    async fn p7_hub_path_refuses_carried_denial_and_records_hub_denials() {
        let handle = WorkspaceHandle::for_test();
        handle.create_session("s").expect("session");
        let session = handle.session("s").unwrap();
        session.set_yolo_mode(true);
        let accesses = mcp_deploy();
        let run = |a: &[AccessKind]| {
            let (handle, session) = (handle.clone(), session.clone());
            let a = a.to_vec();
            async move {
                enforce_hub_policy(
                    &handle,
                    &session,
                    "s",
                    "call-1",
                    "srv__deploy",
                    &a,
                    &a,
                    HubCallFacts::default(),
                )
                .await
            }
        };
        run(&accesses)
            .await
            .expect("always-approve, nothing carried: runs");
        assert!(
            session.peer_influence().denials().snapshot().is_empty(),
            "an allowed call records nothing"
        );
        let key = crate::permission::denial_keys_for(
            &accesses[0],
            None,
            None,
            std::path::Path::new("/"),
            None,
        )
        .remove(0);
        session.peer_influence().denials().carry(
            "m-1",
            &[fuigo_peer::DenialStamp {
                tool_kind: key.kind.clone(),
                target_hash: key.hash.clone(),
            }],
        );
        let err = run(&accesses)
            .await
            .expect_err("carried denial: refused under always-approve");
        assert!(err.to_string().contains("laundering_refused"), "{err}");
        assert_eq!(session.peer_influence().denials().take_hits().len(), 1);
        assert_eq!(
            session.peer_influence().denials().snapshot(),
            vec![key],
            "the hub refusal is recorded"
        );
        let other = [AccessKind::MCPTool {
            name: "srv__list".into(),
            input: serde_json::json!({}),
        }];
        run(&other).await.expect("an unrelated call still runs");
    }

    /// Packet 7 round 3 (item 1): on the hub path a guard denial is recorded; a refusal for lack of a prompt is not.
    #[tokio::test]
    async fn p7r3_hub_records_a_guard_denial_but_not_an_unshown_prompt() {
        let handle = WorkspaceHandle::for_test();
        handle.create_session("s").expect("session");
        let session = handle.session("s").unwrap();
        session.peer_influence().set(true);
        let err = protected_edit(&handle, "s")
            .await
            .expect_err("guard denial");
        assert!(err.to_string().contains("/peers clear-influence"), "{err}");
        assert_eq!(
            session.peer_influence().denials().ring_len(),
            1,
            "a packet 6 guard denial is recorded"
        );
        // A call that needs a prompt where no prompt exists is refused but is not a denial.
        handle.create_session("t").expect("session");
        let t = handle.session("t").unwrap();
        let a = mcp_deploy();
        let err = enforce_hub_policy(
            &handle,
            &t,
            "t",
            "c",
            "srv__deploy",
            &a,
            &a,
            HubCallFacts::default(),
        )
        .await;
        if let Err(e) = err {
            assert_eq!(
                t.peer_influence().denials().ring_len(),
                0,
                "a prompt never shown records nothing: {e}"
            );
        }
    }

    /// Packet 7 round 3 (item 3): a panic while computing the carried-list keys fails closed (the generic
    /// `laundering_refused` refusal) when a list is carried, and is not recorded as a denial.
    #[tokio::test]
    async fn p7r3_hub_key_computation_panic_fails_closed_with_a_carried_list() {
        let handle = WorkspaceHandle::for_test();
        handle.create_session("s").expect("session");
        let session = handle.session("s").unwrap();
        session.set_yolo_mode(true);
        let a = [AccessKind::Bash("__p7r3_panic_keys__".into())];
        let run = || {
            enforce_hub_policy(
                &handle,
                &session,
                "s",
                "c",
                "bash",
                &a,
                &a,
                HubCallFacts::default(),
            )
        };
        // Nothing carried: the keys are never computed, the panic hook is never reached.
        let before = run().await;
        assert!(before.is_ok(), "{before:?}");
        session.peer_influence().denials().carry(
            "m",
            &[fuigo_peer::DenialStamp {
                tool_kind: "bash".into(),
                target_hash: "sha256:00".into(),
            }],
        );
        let err = run().await.expect_err("fail closed");
        assert!(err.to_string().contains("laundering_refused"), "{err}");
        assert_eq!(
            session.peer_influence().denials().ring_len(),
            0,
            "an unchecked refusal records nothing"
        );
    }
}
