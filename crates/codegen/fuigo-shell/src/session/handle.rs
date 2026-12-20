//! `SessionHandle`: the `Clone + Send` proxy for interacting with a session actor.
//!
//! Callers hold a `SessionHandle` and send `SessionCommand` messages via the internal channel.
use super::commands::SessionCommand;
use super::persistence::{LocalFeedbackEntry, PersistenceMsg};
use agent_client_protocol as acp;
use fuigo_file_utils::queue::UploadQueue;
use fuigo_hunk_tracker::HunkTrackerHandle;
use fuigo_sampling_types::ReasoningEffort;
use std::collections::{HashMap, HashSet};
use tokio::sync::{mpsc, oneshot};
/// A session's current hook registry, shared between its actor (the only writer, on every hook or plugin reload) and its `SessionHandle`.
/// Subagents copy their parent's registry from the handle at spawn, so a spawn-time snapshot here would hide every mid-session reload from them,
/// including the trust grant that admitted the project's hooks and every plugin hook delivered by a reload.
#[derive(Clone, Default)]
pub struct LiveHookRegistry(std::sync::Arc<parking_lot::RwLock<HookSnapshot>>);

#[derive(Default)]
struct HookSnapshot {
    registry: Option<std::sync::Arc<fuigo_hooks::discovery::HookRegistry>>,
    has_model_hooks: bool,
}
impl LiveHookRegistry {
    pub fn new(registry: Option<std::sync::Arc<fuigo_hooks::discovery::HookRegistry>>) -> Self {
        let live = Self::default();
        live.set(registry);
        live
    }
    pub(crate) fn has_model_hooks(&self) -> bool {
        self.0.read().has_model_hooks
    }
    /// The registry the session fires now.
    pub fn get(&self) -> Option<std::sync::Arc<fuigo_hooks::discovery::HookRegistry>> {
        self.0.read().registry.clone()
    }
    pub fn set(&self, registry: Option<std::sync::Arc<fuigo_hooks::discovery::HookRegistry>>) {
        use fuigo_hooks::config::HandlerType;
        let has_model_hooks = registry.as_ref().is_some_and(|registry| {
            registry
                .all_hooks()
                .iter()
                .any(|hook| matches!(hook.handler_type, HandlerType::Prompt | HandlerType::Agent))
        });
        *self.0.write() = HookSnapshot {
            registry,
            has_model_hooks,
        };
    }
}
impl std::fmt::Debug for LiveHookRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveHookRegistry")
            .field("hooks", &self.get().map(|r| r.len()))
            .finish()
    }
}
/// A session's own plugin registry (the one its agent was built with), shared between its actor (the only writer: the actor
/// literal and `apply_plugin_registry_snapshot`) and its `SessionHandle`. Task validation and `inherit_skills` read the
/// parent's registry from here, so they accept exactly the plugin agent types the parent's Task enum advertises.
#[derive(Clone, Default)]
pub struct LivePluginRegistry(
    std::sync::Arc<
        parking_lot::RwLock<Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>>>,
    >,
);
impl LivePluginRegistry {
    pub fn new(registry: Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>>) -> Self {
        Self(std::sync::Arc::new(parking_lot::RwLock::new(registry)))
    }
    /// The registry the session uses now.
    pub fn get(&self) -> Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>> {
        self.0.read().clone()
    }
    pub fn set(&self, registry: Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>>) {
        *self.0.write() = registry;
    }
}
impl std::fmt::Debug for LivePluginRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LivePluginRegistry")
            .field("plugins", &self.get().map(|r| r.len()))
            .finish()
    }
}
/// The handle of the scheduler actor a session's toolset runs, shared between its actor (which re-points it after a
/// zero-turn model switch builds a new toolset and scheduler) and its `SessionHandle` (read by park and child spawn).
#[derive(Clone, Default)]
pub struct LiveSchedulerHandle(
    std::sync::Arc<
        parking_lot::RwLock<
            Option<fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle>,
        >,
    >,
);
impl LiveSchedulerHandle {
    pub fn new(
        handle: Option<
            fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle,
        >,
    ) -> Self {
        Self(std::sync::Arc::new(parking_lot::RwLock::new(handle)))
    }
    /// The scheduler the session's toolset runs now.
    pub fn get(
        &self,
    ) -> Option<fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle> {
        self.0.read().clone()
    }
    pub fn set(
        &self,
        handle: Option<
            fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle,
        >,
    ) {
        *self.0.write() = handle;
    }
}
impl std::fmt::Debug for LiveSchedulerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveSchedulerHandle")
            .field("present", &self.0.read().is_some())
            .finish()
    }
}
/// Coarse lifecycle state of a session as known to the leader/agent.
///
/// A fuigo session is a resumable log on disk with no terminal status field of its own, so "liveness" is residency plus turn state, not a pid.
/// The agent's join-handle supervisor tracks this per session so a panicked actor is demoted to `Dormant` instead of lingering in the roster.
/// This is the data source the roster/dashboard reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionLiveState {
    /// Resident actor, a turn is currently running.
    Working,
    /// Resident actor, no turn in flight.
    IdleResident,
    /// On disk, not resident (idle-unloaded or never loaded this run).
    Dormant,
    /// Finished and resumable (terminal marker on disk).
    Completed,
    /// Actor panicked / load failed: the `JoinHandle` ended with no terminal marker.
    /// Harmless to reap; the conversation persists and demotes to `Dormant` on the next disk scan.
    DeadFailed,
    /// A load or resume is building the actor.
    Attaching,
}
/// `_meta` key carrying [`SessionHandle::scheduler_background_loops`] on the `session/new` and `session/load` responses.
/// Defined here so the shell that publishes it and the clients that read it share one spelling.
pub const SCHEDULER_BACKGROUND_LOOPS_META_KEY: &str = "fuigo/schedulerBackgroundLoops";
/// Everything the `session/new` reply reads from session state; built before the actor task starts so the reply cannot wait on it.
#[derive(Clone)]
pub struct SpawnSnapshot {
    pub applied_tool_overrides: Option<fuigo_sampling_types::ToolOverrides>,
}
/// Permission event receivers are returned separately from `spawn_session_actor` and should be stored/managed by the caller.
#[derive(Clone)]
pub struct SessionHandle {
    pub cmd_tx: mpsc::UnboundedSender<SessionCommand>,
    /// Opt-in state and in-flight count the peer inbox reads without asking the actor (shared with the admission state).
    pub(crate) peer_gate: std::sync::Arc<super::message_delivery::PeerGate>,
    /// Persistence channel shared with the actor (used by extension handlers).
    pub(crate) persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    /// Current running prompt/turn id, if any.
    ///
    /// Shared with the session actor so external cancellation paths can target subagents launched by the active turn only.
    pub current_prompt_id: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    /// Open blocking reverse-requests (permission / question / plan-approval), keyed by `tool_call_id`.
    /// Mirrors `current_prompt_id`: the same `Arc` is shared with the session actor, which inserts on issue and removes on resolve.
    /// The roster reads this synchronously to report `NeedsInput`.
    /// This is never persisted.
    pub pending_interactions: crate::session::pending_interaction::PendingInteractions,
    /// Session info (id, cwd), cached for quick access without querying persistence
    pub info: crate::session::info::Info,
    /// Resolved turn limit for this session; lets a spawned subagent inherit the parent's limit.
    /// `None` means unlimited.
    pub max_turns: Option<usize>,
    /// Configured cutoff a subagent inherits, published by the session actor. `None` when unset.
    pub resolved_tool_overrides:
        std::sync::Arc<arc_swap::ArcSwapOption<fuigo_sampling_types::ToolOverrides>>,
    pub hunk_tracker_handle: HunkTrackerHandle,
    /// Actor-based chat state handle; lets callers inspect final conversation state.
    pub chat_state_handle: fuigo_chat_state::ChatStateHandle,
    /// Handle to session signals (used for completion tracking)
    pub signals_handle: super::signals::SessionSignalsHandle,
    /// Shared gate controlling whether the session actor forwards notifications to the client via the gateway.
    /// See [`SessionActor::gateway_enabled`] for details.
    pub gateway_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// See [`SessionActor::status_line_enabled`].
    /// Assigned by [`Self::set_status_line_wanted`] at every attach, and when a client disconnects from a session that stays resident.
    pub status_line_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Session-scoped client gates; `status_line` is the same flag as [`Self::status_line_enabled`].
    pub(crate) client_caps: super::notifications::SessionClientCaps,
    /// MCP server configs for this session (merged local and client-provided).
    /// Stored on the handle so forked sessions can inherit the parent's MCP servers without a round-trip through the session actor.
    ///
    /// This is a snapshot from `spawn_session_actor` time; if the client later sends `UpdateMcpServers`, the handle's copy is NOT updated.
    /// That is fine for forks that happen right after spawn, but callers that need the latest MCP state should query the session actor via command.
    pub mcp_servers: super::mcp_servers::AdmittedMcpServers,
    /// Client-provided MCP servers as admitted by the vendor `mcps` kill-switch, before merging with disk/plugin/managed servers.
    /// Hot-reloads re-merge from this seed; a server the kill-switch rejected cannot reappear because its on-disk attribution vanished mid-session.
    pub initial_client_mcp_servers: crate::session::managed_mcp::ClientMcpSeed,
    /// Stable display path for forked sessions (original project path).
    ///
    /// When set, the hunk tracker extension handler rewrites worktree paths in API responses to this path.
    /// The client UI then shows the original project path, not the worktree path.
    pub display_cwd: Option<String>,
    /// Feedback manager for periodic signal sync.
    /// Exposed so callers can attach GCS upload queue stats for snapshotting into signals.
    pub feedback_manager: std::sync::Arc<crate::session::feedback_manager::FeedbackManager>,
    /// Session-scoped upload queue. Lazily initialized on the first turn that enables trace uploads.
    /// `Arc<OnceLock<_>>` ensures all `SessionHandle` clones share the same underlying queue instance.
    pub(crate) upload_queue: std::sync::Arc<std::sync::OnceLock<UploadQueue>>,
    /// Consecutive upload failures with no confirmed upload in between, driving this session's upload-failure log suppression.
    /// Shared across handle clones but per-session, so one session's bucket outage cannot mute another session's first-failure log.
    /// Each session's unified_log artifact must carry evidence of its own failures.
    pub(crate) upload_failures_since_success: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Session context captured at spawn time so callers can inherit shared runtime state.
    pub tool_context: crate::tools::ToolContext,
    /// The model this session was created with (or switched to via setModel).
    /// Per-session tracking prevents cross-client contamination in leader mode where `MvpAgent.current_model_id` is shared mutable state.
    pub model_id: acp::ModelId,
    pub spawn_snapshot: SpawnSnapshot,
    /// Whether this session's scheduled fires run as detached background subagents.
    /// Copied from the value the spawn resolved for the session's [`AgentRebuildSpec`](crate::session::agent_rebuild::AgentRebuildSpec).
    /// It is pinned for the session's whole life exactly like the fire side.
    /// Published to clients on the `session/new` / `session/load` response.
    /// Clients then describe the fires this session will actually get rather than re-resolving a setting that may have flipped since spawn.
    pub scheduler_background_loops: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    /// The selected context window in tokens, 0 for none, shared with the session actor.
    pub context_window_selection: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// YOLO (auto-approve) mode for this session.
    /// Per-session tracking prevents cross-client contamination in leader mode where one client enabling YOLO could affect another client's sessions.
    pub yolo_mode: bool,
    /// Explicit origin client metadata captured when the session was created.
    /// Used for per-session User-Agent rendering and for scoping leader-mode client behaviors like yolo broadcasts.
    pub origin_client: Option<crate::http::OriginClientInfo>,
    /// Whether the client that created this session advertised `fuigo/codeNavigation.enabled`.
    /// Stored per-session for leader mode.
    /// A later `initialize()` from a different client cannot retroactively change code-nav eligibility for already-running sessions.
    pub code_nav_enabled: bool,
    /// Whether the `ask_user_question` tool is exposed for this session.
    /// The gates are `_meta.askUserQuestion` / `--no-ask-user` and the remote settings / config / env gate.
    /// Subagents deliberately do not inherit it.
    pub ask_user_question_enabled: bool,
    /// Whether this session was spawned non-interactive (`startupHints.nonInteractive`, e.g. headless `-p` / SDK).
    /// Stored per-session so subagents inherit it at spawn.
    pub non_interactive: bool,
    /// Plan mode tracker, shared with the session actor via Arc.
    /// Exposed so the `fuigo/toggle_plan_mode` handler can toggle plan mode without going through the session command channel.
    pub plan_mode: std::sync::Arc<parking_lot::Mutex<crate::session::plan_mode::PlanModeTracker>>,
    /// The actor's live prompt mode (shared Arc), read with `plan_mode` to advertise `modes.current` on attach.
    /// Read directly so an attach never waits on an actor that is mid-turn.
    pub current_prompt_mode:
        std::sync::Arc<parking_lot::Mutex<crate::session::plan_mode::PromptMode>>,
    /// Debug flag: when set to `true`, the next turn unconditionally triggers auto-compaction regardless of context window usage.
    /// Consumed (reset to `false`) atomically on use via `compare_exchange`.
    /// Set via `fuigo/debug/arm_auto_compact`.
    pub force_compact: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub permission_handle: fuigo_workspace::permission::PermissionHandle,
    /// The parent SessionActor's live `Auth401AttributionCallback` (if any).
    /// Exposed on the handle so `MvpAgent::build_subagent_spawn_context` can copy it into the spawn context.
    /// Subagents then inherit the parent's callback rather than getting a fresh one, preserving the parent's session_id on the child's emits.
    pub attribution_callback: Option<fuigo_sampler::SharedAttributionCallback>,
    /// The agent definition name for this session.
    pub agent_name: String,
    /// Built-ins from the same finalized agent, refreshed on a harness switch.
    pub agent_tools: std::sync::Arc<[String]>,
    pub managed_mcp_proxy_base_url: String,
    pub session_default_agent_profile: Option<String>,
    pub restricted_profile: bool,
    /// Subagent types this agent can spawn (from Agent(t1, t2) in tools).
    pub allowed_subagent_types: Option<Vec<String>>,
    /// Hook registry for this session, kept current: the actor republishes it on every reload, so a subagent spawned after `/hooks-trust`, `/hooks reload` or a plugin change inherits what the parent fires NOW.
    pub hook_registry: LiveHookRegistry,
    /// This session's own plugin registry, kept current by the actor (see `LivePluginRegistry`).
    pub plugin_registry: LivePluginRegistry,
    /// Typed workspace operations handle (agent sessions use local ops).
    pub workspace_ops: fuigo_workspace::WorkspaceOps,
    /// Subagents inherit the parent's backend so background tasks and monitors survive the subagent's exit.
    pub terminal_backend: Option<std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>>,
    /// Notification handle for this session's tool bridge.
    /// Subagents use this to reparent surviving tasks' notification handles on exit so events route to the parent's notification bridge.
    pub tools_notification_handle: Option<fuigo_tools::notification::types::ToolNotificationHandle>,
    /// Subagents inherit the parent's handle so scheduled tasks survive the subagent's exit. Kept pointing at the scheduler
    /// the session's toolset runs (see `LiveSchedulerHandle`).
    pub scheduler_handle: LiveSchedulerHandle,
}
impl SessionHandle {
    /// Peer admission (packet 4), in-process only: one round trip to the actor. `None` when the session is gone.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn terminal_peer_admin(
        &self,
        client: u64,
        cmd: super::peer_admission::PeerAdminCmd,
    ) -> Option<super::peer_admission::PeerAdminReply> {
        use super::peer_admission::PeerAdminCmd;
        self.peer_admin(PeerAdminCmd::Terminal {
            client,
            cmd: Box::new(cmd),
        })
        .await
    }

    async fn peer_admin(
        &self,
        cmd: super::peer_admission::PeerAdminCmd,
    ) -> Option<super::peer_admission::PeerAdminReply> {
        let (respond_to, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::PeerAdmission { cmd, respond_to })
            .ok()?;
        rx.await.ok()
    }

    /// Submit a message from a peer: admit, hold or refuse (S4). With `features.peer_messaging` off nothing is sent or stored.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn submit_peer_message(
        &self,
        envelope: fuigo_peer::Envelope,
    ) -> super::peer_admission::PeerSubmit {
        use super::peer_admission::{PeerAdminCmd, PeerAdminReply, PeerSubmit};
        if !super::peer_message::peer_messaging_enabled() {
            return PeerSubmit::Outcome(fuigo_peer::DeliveryOutcome::Rejected {
                reason: fuigo_peer::RejectReason::Unavailable,
            });
        }
        match self
            .peer_admin(PeerAdminCmd::Submit(Box::new(envelope)))
            .await
        {
            Some(PeerAdminReply::Submit(r)) => r,
            _ => PeerSubmit::SessionClosed,
        }
    }

    /// Operator releases a held message. Needs the single-use token from [`Self::list_held_peer_messages`].
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn release_peer_message(
        &self,
        message_id: &str,
        token: &str,
    ) -> Result<super::peer_admission::ReleaseOutcome, super::peer_admission::ReleaseError> {
        use super::peer_admission::{PeerAdminCmd, PeerAdminReply, ReleaseError};
        if !super::peer_message::peer_messaging_enabled() {
            return Err(ReleaseError::Unavailable);
        }
        match self
            .peer_admin(PeerAdminCmd::Release {
                message_id: message_id.into(),
                token: token.into(),
            })
            .await
        {
            Some(PeerAdminReply::Release(r)) => r,
            _ => Err(ReleaseError::NotFound),
        }
    }

    /// Operator refuses a held message.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn reject_peer_message(
        &self,
        message_id: &str,
        token: &str,
    ) -> Result<(), super::peer_admission::ReleaseError> {
        use super::peer_admission::{PeerAdminCmd, PeerAdminReply, ReleaseError};
        if !super::peer_message::peer_messaging_enabled() {
            return Err(ReleaseError::Unavailable);
        }
        match self
            .peer_admin(PeerAdminCmd::Reject {
                message_id: message_id.into(),
                token: token.into(),
            })
            .await
        {
            Some(PeerAdminReply::Reject(r)) => r,
            _ => Err(ReleaseError::NotFound),
        }
    }

    /// Held messages with fresh tokens (old tokens die). Empty with the flag off.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn list_held_peer_messages(&self) -> Vec<super::peer_admission::HeldSummary> {
        use super::peer_admission::{PeerAdminCmd, PeerAdminReply};
        if !super::peer_message::peer_messaging_enabled() {
            return Vec::new();
        }
        match self.peer_admin(PeerAdminCmd::ListHeld).await {
            Some(PeerAdminReply::Held(h)) => h,
            _ => Vec::new(),
        }
    }

    /// Held rows with EMPTY tokens; voids no token (the ACP event pump reads this, never `list_held_peer_messages`).
    pub(crate) async fn peer_held_snapshot(&self) -> Vec<super::peer_admission::HeldSummary> {
        use super::peer_admission::{PeerAdminCmd, PeerAdminReply};
        if !super::peer_message::peer_messaging_enabled() {
            return Vec::new();
        }
        match self.peer_admin(PeerAdminCmd::HeldSnapshot).await {
            Some(PeerAdminReply::Held(h)) => h,
            _ => Vec::new(),
        }
    }

    /// The session actor has gone (its command channel is closed).
    pub(crate) fn peer_actor_gone(&self) -> bool {
        self.cmd_tx.is_closed()
    }

    /// The host sets opt-in, inbound policy and operator presence for this session.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn configure_peer_admission(
        &self,
        config: super::peer_admission::PeerAdmissionConfig,
    ) {
        if !super::peer_message::peer_messaging_enabled() {
            return;
        }
        let _ = self
            .peer_admin(super::peer_admission::PeerAdminCmd::Configure(config))
            .await;
    }

    /// Collect delivery notices (released, expired, refused, re-held) recorded since the last call.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) async fn take_peer_notices(&self) -> Vec<super::peer_admission::PeerNotice> {
        if !super::peer_message::peer_messaging_enabled() {
            return Vec::new();
        }
        match self
            .peer_admin(super::peer_admission::PeerAdminCmd::TakeNotices)
            .await
        {
            Some(super::peer_admission::PeerAdminReply::Notices(n)) => n,
            _ => Vec::new(),
        }
    }

    pub(crate) fn message_delivery(&self) -> super::message_delivery::MessageDeliveryHandle {
        super::message_delivery::MessageDeliveryHandle::new(
            self.cmd_tx.clone(),
            self.info.id.0.to_string(),
        )
        .with_gate(self.peer_gate.clone())
    }
    /// Last assistant `model_id` / `model_fingerprint` in conversation (global, not turn-scoped).
    pub(crate) async fn get_model_metadata(&self) -> fuigo_chat_state::ModelMetadata {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::GetModelMetadata { responds_to: tx })
            .is_ok()
        {
            rx.await.unwrap_or_default()
        } else {
            fuigo_chat_state::ModelMetadata::default()
        }
    }
    /// Move a foreground bash command to background by tool_call_id.
    /// Returns `true` if a matching foreground process was found and unblocked.
    pub(crate) async fn background_foreground_command(&self, tool_call_id: &str) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::BackgroundForegroundCommand {
                tool_call_id: tool_call_id.to_string(),
                respond_to: tx,
            })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }
    /// Routes through the session actor to the ToolBridge's TerminalBackend.
    pub(crate) async fn kill_background_task(
        &self,
        task_id: &str,
        source: fuigo_tools::types::KillSource,
    ) -> Result<fuigo_tools::types::KillOutcome, String> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::KillBackgroundTask {
                task_id: task_id.to_string(),
                source,
                park: None,
                respond_to: tx,
            })
            .is_err()
        {
            return Err("session not found".to_string());
        }
        rx.await.unwrap_or(Err("session actor died".to_string()))
    }
    /// Ask the actor to write `resume_status.json` before a close/unload; bounded so a busy actor cannot stall the caller.
    pub(crate) async fn persist_resume_status(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::PersistResumeStatus { respond_to: tx })
            .is_err()
        {
            return;
        }
        let _ = tokio::time::timeout(crate::session::resume_status::PERSIST_ACK_TIMEOUT, rx).await;
    }
    pub(crate) async fn control_scheduler(
        &self,
        action: crate::extensions::task::SchedulerControl,
    ) -> Result<String, String> {
        let (respond_to, reply) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ControlScheduler { action, respond_to })
            .map_err(|_| "session not found")?;
        reply.await.map_err(|_| "session actor died")?
    }
    pub(crate) async fn delete_scheduled_task(&self, task_id: &str) -> Result<bool, String> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::DeleteScheduledTask {
                task_id: task_id.to_string(),
                respond_to: tx,
            })
            .is_err()
        {
            return Err("session not found".to_string());
        }
        rx.await.unwrap_or(Err("session actor died".to_string()))
    }
    /// Returns `true` if the session has work in flight: a running turn or queued inputs (`running_task.is_some() || !pending_inputs.is_empty()`).
    ///
    /// Used by the leader's idle-unload decision on client disconnect.
    /// Falls back to `true` (conservative: keep the session resident, never unload) if the actor is unreachable.
    pub async fn is_busy(&self) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::IsBusy { respond_to: tx })
            .is_err()
        {
            return true;
        }
        rx.await.unwrap_or(true)
    }
    /// List all background tasks.
    /// Routes through the session actor to the ToolBridge's TerminalBackend.
    pub async fn list_tasks(&self) -> Option<Vec<fuigo_tools::types::TaskSnapshot>> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ListTasks { respond_to: tx })
            .is_err()
        {
            return None;
        }
        rx.await.unwrap_or(None)
    }
    /// Get hooks list for the pager modal.
    pub(crate) async fn get_hooks_list(
        &self,
    ) -> Option<fuigo_hooks_plugins_types::HooksListResponse> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::GetHooksList { respond_to: tx })
            .is_err()
        {
            return None;
        }
        rx.await.ok()
    }
    /// Execute a hooks management action from the pager modal.
    pub(crate) async fn execute_hooks_action(
        &self,
        action: fuigo_hooks_plugins_types::HooksAction,
    ) -> Option<fuigo_hooks_plugins_types::ActionOutcome> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::HooksAction {
                action,
                respond_to: tx,
            })
            .is_err()
        {
            return None;
        }
        rx.await.ok()
    }
    /// Execute a plugins management action from the pager modal.
    pub(crate) async fn execute_plugins_action(
        &self,
        action: fuigo_hooks_plugins_types::PluginsAction,
    ) -> Option<fuigo_hooks_plugins_types::ActionOutcome> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::PluginsAction {
                action,
                respond_to: tx,
            })
            .is_err()
        {
            return None;
        }
        rx.await.ok()
    }
    /// This session's plugin registry, including plugins loaded via `_meta.pluginDirs`.
    pub(crate) async fn plugins_list(
        &self,
    ) -> Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::PluginsList { respond_to: tx })
            .is_err()
        {
            return None;
        }
        rx.await.ok().flatten()
    }
    /// Snapshot the session's live MCP client pool for subagent inheritance.
    pub(crate) async fn snapshot_mcp_pool(
        &self,
    ) -> Option<crate::session::mcp_servers::SharedMcpPool> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SnapshotMcpPool { respond_to: tx })
            .ok()?;
        rx.await.ok().flatten()
    }
    /// Snapshot the session's client-registered hooks for subagent inheritance.
    /// A dead actor or dropped reply fails open to no hooks, warned since it drops the inherited deny gate.
    pub(crate) async fn snapshot_client_hooks(&self) -> crate::extensions::hooks::ClientHooks {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::SnapshotClientHooks { respond_to: tx })
            .is_err()
        {
            tracing::warn!(
                "snapshot_client_hooks: session actor gone; subagent inherits no client hooks"
            );
            return Default::default();
        }
        rx.await.unwrap_or_else(|_| {
            tracing::warn!(
                "snapshot_client_hooks: reply dropped; subagent inherits no client hooks"
            );
            Default::default()
        })
    }
    /// Snapshot the session's resolved tool schema for verbatim-fork inheritance.
    /// A dead actor or dropped reply fails open to an empty list (child then builds its own toolset, same as a non-fork spawn).
    pub(crate) async fn snapshot_tool_definitions(&self) -> Vec<fuigo_sampling_types::ToolSpec> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::SnapshotToolDefinitions { respond_to: tx })
            .is_err()
        {
            tracing::warn!(
                "snapshot_tool_definitions: session actor gone; fork child inherits no parent tools"
            );
            return Vec::new();
        }
        rx.await.unwrap_or_else(|_| {
            tracing::warn!(
                "snapshot_tool_definitions: reply dropped; fork child inherits no parent tools"
            );
            Vec::new()
        })
    }
    pub(crate) async fn workflow_catalog_state(&self) -> (bool, bool) {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::GetWorkflowCatalogState { respond_to: tx })
            .is_err()
        {
            return (false, false);
        }
        rx.await.unwrap_or((false, false))
    }
    pub(crate) async fn list_available_commands(
        &self,
    ) -> crate::session::slash_commands::ListCommandsResponse {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ListAvailableCommands { respond_to: tx })
            .is_err()
        {
            return crate::session::slash_commands::ListCommandsResponse::default();
        }
        rx.await
            .unwrap_or_else(|_| crate::session::slash_commands::ListCommandsResponse::default())
    }
    /// Record whether the client now on this session draws a status row.
    ///
    /// Assigned rather than raised and lowered from separate events.
    /// A resident session outlives its clients, and the disconnect sweep hands the decision to an attach that is already in flight.
    /// An attach that only raised the flag would leave the previous client's row enabled, and the session would keep building payloads nobody draws.
    pub(crate) fn set_status_line_wanted(&self, wanted: bool) {
        self.status_line_enabled
            .store(wanted, std::sync::atomic::Ordering::Relaxed);
    }
    /// Record whether the client now on this session wants live `user_message_chunk` during a prompt.
    /// Assigned, like [`Self::set_status_line_wanted`], so a later attach can switch it off again.
    pub(crate) fn set_user_message_echo_wanted(&self, wanted: bool) {
        self.client_caps
            .user_message_echo
            .store(wanted, std::sync::atomic::Ordering::Relaxed);
    }
    /// Record whether the clients now on this session draw MCP image thumbnails (R-449). Assigned on every attach (a
    /// leader ORs its subscribers), and cleared when the last client that draws them leaves a leader session.
    pub(crate) fn set_inline_image_previews_wanted(&self, wanted: bool) {
        self.client_caps
            .inline_image_previews
            .store(wanted, std::sync::atomic::Ordering::Relaxed);
    }
    /// Ask for a fresh status-line snapshot.
    /// Used when a client attaches: the notification is transient, so there is nothing to replay.
    /// The emitter re-reads the capability when the wake lands, so [`Self::set_status_line_wanted`] has to be stored before this is sent.
    pub(crate) fn request_status_snapshot(&self) {
        let _ = self.cmd_tx.send(SessionCommand::EmitStatusSnapshot);
    }
    /// Replace the live session's client-registered hooks (see `SessionCommand::SetClientHooks`).
    pub(crate) fn set_client_hooks(&self, hooks: crate::extensions::hooks::ClientHooks) {
        let _ = self.cmd_tx.send(SessionCommand::SetClientHooks { hooks });
    }
    pub(crate) async fn get_mcp_status(&self) -> crate::extensions::mcp::McpStatusSnapshot {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::GetMcpStatus { respond_to: tx })
            .is_err()
        {
            return Default::default();
        }
        rx.await.unwrap_or_default()
    }
    pub(crate) async fn toggle_mcp_server(
        &self,
        server_name: String,
        enabled: bool,
        server_config: Option<agent_client_protocol::McpServer>,
    ) -> Result<(), agent_client_protocol::Error> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ToggleMcpServer {
                server_name,
                enabled,
                server_config,
                respond_to: tx,
            })
            .is_err()
        {
            return Err(crate::acp_error::session_unavailable("session closed"));
        }
        rx.await
            .map_err(|_| crate::acp_error::session_unavailable("session closed"))?
    }
    pub(crate) async fn toggle_mcp_tool(
        &self,
        server_name: String,
        tool_name: String,
        enabled: bool,
    ) -> Result<(), agent_client_protocol::Error> {
        self.toggle_mcp_tool_with_source(server_name, tool_name, enabled, false)
            .await
    }
    pub(crate) async fn toggle_managed_gateway_tool(
        &self,
        server_name: String,
        tool_name: String,
        enabled: bool,
    ) -> Result<(), agent_client_protocol::Error> {
        self.toggle_mcp_tool_with_source(server_name, tool_name, enabled, true)
            .await
    }
    async fn toggle_mcp_tool_with_source(
        &self,
        server_name: String,
        tool_name: String,
        enabled: bool,
        is_managed_gateway: bool,
    ) -> Result<(), agent_client_protocol::Error> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ToggleMcpTool {
                server_name,
                tool_name,
                enabled,
                is_managed_gateway,
                respond_to: tx,
            })
            .is_err()
        {
            return Err(crate::acp_error::session_unavailable("session closed"));
        }
        rx.await
            .map_err(|_| crate::acp_error::session_unavailable("session closed"))?
    }
    pub(crate) async fn managed_gateway_disabled_tool_names(
        &self,
    ) -> HashMap<String, HashSet<String>> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::GetManagedGatewayDisabledTools { respond_to: tx })
            .is_err()
        {
            return HashMap::new();
        }
        rx.await.unwrap_or_default()
    }
    pub(crate) async fn retry_auth_required_servers(&self) {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::RetryAuthRequiredServers { respond_to: tx })
            .is_err()
        {
            return;
        }
        let _ = rx.await;
    }
    pub async fn call_mcp_tool(
        &self,
        server_name: String,
        server_url: Option<String>,
        tool_name: String,
        arguments: serde_json::Value,
    ) -> Result<crate::extensions::mcp::McpCallResponse, String> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::CallMcpTool {
                server_name,
                server_url,
                tool_name,
                arguments,
                respond_to: tx,
            })
            .is_err()
        {
            return Err("session closed".to_string());
        }
        rx.await
            .unwrap_or_else(|_| Err("session closed".to_string()))
    }
    pub(crate) async fn read_mcp_resource(
        &self,
        server_name: String,
        uri: String,
    ) -> Result<crate::extensions::mcp::McpReadResourceResponse, String> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::ReadMcpResource {
                server_name,
                uri,
                respond_to: tx,
            })
            .is_err()
        {
            return Err("session closed".to_string());
        }
        rx.await
            .unwrap_or_else(|_| Err("session closed".to_string()))
    }
    pub(crate) async fn mcp_auth_status(&self) -> Vec<crate::extensions::mcp::McpAuthStatusEntry> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::McpAuthStatus { respond_to: tx })
            .is_err()
        {
            return vec![];
        }
        rx.await.unwrap_or_default()
    }
    pub(crate) async fn mcp_auth_trigger(
        &self,
        server_name: String,
        request_id: uuid::Uuid,
    ) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::McpAuthTrigger {
                server_name,
                request_id,
                respond_to: tx,
            })
            .is_err()
        {
            return Err("session closed".to_string());
        }
        rx.await
            .unwrap_or_else(|_| Err("session closed".to_string()))
    }
    /// Emit a PluginUpdatesInstalled notification to the session.
    /// Fire-and-forget; no response expected.
    pub(crate) async fn notify_plugin_updates(&self, updates: Vec<(String, String, String)>) {
        let _ = self
            .cmd_tx
            .send(SessionCommand::NotifyPluginUpdates { updates });
    }
    /// Send a feedback entry to the persistence actor; logs on a closed channel.
    pub(crate) fn persist_feedback(&self, entry: LocalFeedbackEntry) {
        if self
            .persistence_tx
            .send(PersistenceMsg::Feedback(entry))
            .is_err()
        {
            tracing::warn!(
                session_id = %self.info.id.0,
                "feedback persistence channel closed; entry dropped",
            );
        }
    }
}
pub(crate) fn load_context_window_selection(
    selection: &std::sync::atomic::AtomicU64,
) -> Option<std::num::NonZeroU64> {
    std::num::NonZeroU64::new(selection.load(std::sync::atomic::Ordering::Relaxed))
}
