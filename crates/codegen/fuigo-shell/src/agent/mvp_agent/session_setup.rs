//! ACP [session setup]: the four methods that create, attach to, and free a session.
//! Split from `acp_agent.rs`, whose trait impl delegates all four.
//!
//! [session setup]: https://agentclientprotocol.com/protocol/v1/session-setup
use super::reasoning_effort::{
    EffortTarget, NewSessionEffort, resolve_new_session_effort_hint, split_new_session_effort,
};
use super::sampler_prewarm::spawn_sampler_transport_prewarm;
use super::*;
use crate::agent::models::Fallback;
use crate::agent::session_metrics::SessionStartKind;
use crate::session::storage::ReplayToolCollapser;
use fuigo_workspace::permission::launch_policy;
/// Refusals resume must give verbatim, so a test cannot mistake some other `invalid_params` for the guard it is pinning.
pub(super) const RESUME_REFUSES_CHAT: &str =
    "session/resume is not supported for chat sessions; use session/load";
pub(super) const RESUME_REFUSES_EXTRA_DIRS: &str =
    "session/resume does not support additionalDirectories";
const TOOL_OVERRIDES_ECHO_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
/// How long `session/load` waits for the actor to enqueue the durable `background_tasks` snapshot.
const BACKGROUND_TASKS_SNAPSHOT_ACK_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
async fn read_applied_tool_overrides(
    cmd_tx: &tokio::sync::mpsc::UnboundedSender<SessionCommand>,
) -> Option<fuigo_sampling_types::ToolOverrides> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if cmd_tx
        .send(SessionCommand::GetToolOverrides { respond_to: tx })
        .is_err()
    {
        tracing::warn!("tool-overrides echo: session actor command channel closed");
        return None;
    }
    match tokio::time::timeout(TOOL_OVERRIDES_ECHO_BUDGET, rx).await {
        Ok(Ok(overrides)) => overrides,
        Ok(Err(_)) => {
            tracing::warn!("tool-overrides echo: session actor dropped the response channel");
            None
        }
        Err(_) => {
            tracing::warn!("tool-overrides echo exceeded its budget; continuing without echo");
            None
        }
    }
}
/// The default-model `session/new` echo: the signature admits only spawn-time data, never an actor channel, so this reply path cannot wait on session startup.
fn spawn_snapshot_tool_overrides(
    snapshot: &crate::session::SpawnSnapshot,
) -> Option<fuigo_sampling_types::ToolOverrides> {
    snapshot.applied_tool_overrides.clone()
}
/// Where the `session/new` reply's `toolOverrides` echo comes from — the whole of U022's SpawnSnapshot half.
///
/// The default-model reply reads spawn-time data only, so `session/new` returns while MCP tools and
/// the rest of the actor's startup work are still in flight. Only a custom-model switch round-trips
/// to the actor, because the switch is the one thing that resolves an override after spawn.
///
/// The arm ORDER is load-bearing and is the thing the test pins: the guarded arm must come first, or
/// the catch-all `Some(handle)` swallows the default-model case and the reply waits on the actor again.
pub(super) async fn new_session_tool_overrides_echo(
    handle: Option<&crate::session::SessionHandle>,
    session_id: &acp::SessionId,
    default_model: bool,
) -> Option<fuigo_sampling_types::ToolOverrides> {
    match handle {
        Some(handle) if default_model => spawn_snapshot_tool_overrides(&handle.spawn_snapshot),
        Some(handle) => read_applied_tool_overrides(&handle.cmd_tx).await,
        None => {
            tracing::warn!(
                session_id = %session_id.0,
                "session/new toolOverrides echo: session handle not found"
            );
            None
        }
    }
}
fn insert_applied_tool_overrides(
    meta: &mut serde_json::Map<String, serde_json::Value>,
    echo: Option<&fuigo_sampling_types::ToolOverrides>,
) {
    if let Some(overrides) = echo {
        meta.insert(
            "toolOverrides".to_string(),
            serde_json::to_value(overrides).expect("ToolOverrides is always serializable"),
        );
    }
}
/// Parse the client-claimed `_meta.sessionKind` on `session/new`.
/// `headless` is the only client-minted kind; the `subagent*` namespace is server-owned.
/// Other values stay forward-compatible and leave the session unstamped.
fn parse_client_session_kind(meta: Option<&acp::Meta>) -> Result<Option<String>, acp::Error> {
    let Some(kind) = meta
        .and_then(|m| m.get("sessionKind").or_else(|| m.get("session_kind")))
        .and_then(|v| v.as_str())
    else {
        return Ok(None);
    };
    if kind == "headless" {
        return Ok(Some(kind.to_owned()));
    }
    if kind.starts_with("subagent") {
        return Err(crate::acp_error::invalid_params(
            "_meta.sessionKind uses the server-reserved subagent namespace",
        ));
    }
    tracing::warn!(kind, "ignoring unsupported _meta.sessionKind claim");
    Ok(None)
}
/// Per-client capabilities for one session.
/// Leader mode injects these per request, so they belong to the request rather than to the agent.
struct ClientCaps {
    code_nav: bool,
    terminal: bool,
    fs_read: bool,
    fs_write: bool,
}
/// What an attach recovers from disk before the plan mode moves into the actor.
/// It holds telemetry counters and the parked approval the rebuilt actor has to re-ask.
struct RestoredSignals {
    compaction_count: u64,
    turn_count: u64,
    tool_call_count: u64,
    plan_mode_state: fuigo_telemetry::events::PlanModeState,
    /// A parked `exit_plan_mode` approval must be re-issued once a client is back.
    awaiting_plan_approval: bool,
}
impl RestoredSignals {
    fn read(
        signals: Option<&crate::session::signals::SessionSignals>,
        plan_mode: Option<&crate::session::plan_mode::PlanModeSnapshot>,
    ) -> Self {
        use crate::session::plan_mode::PlanModeState;
        use fuigo_telemetry::events::PlanModeState as Reported;
        Self {
            compaction_count: signals.map(|s| s.compaction_count as u64).unwrap_or(0),
            turn_count: signals.map(|s| s.turn_count as u64).unwrap_or(0),
            tool_call_count: signals.map(|s| s.tool_call_count as u64).unwrap_or(0),
            plan_mode_state: match plan_mode.map(|s| s.state) {
                Some(PlanModeState::Pending) => Reported::Pending,
                Some(PlanModeState::Active | PlanModeState::ExitPending) => Reported::Active,
                Some(PlanModeState::Inactive) | None => Reported::Inactive,
            },
            awaiting_plan_approval: plan_mode.is_some_and(|s| s.awaiting_plan_approval),
        }
    }
}
/// Which ACP method is attaching to an existing session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AttachOperation {
    Load,
    Resume,
}
impl AttachOperation {
    pub(super) fn start_kind(self) -> SessionStartKind {
        match self {
            Self::Load => SessionStartKind::Load,
            Self::Resume => SessionStartKind::Resume,
        }
    }
}
/// What the two attach methods do differently, decided in one exhaustive match so a branch further down cannot quietly skip [`AttachOperation`].
/// It is not carried in the request's `_meta`, where resume used to write it: that lets a client spoof it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttachPolicy {
    /// Skip the transcript replay before responding.
    pub(super) no_replay: bool,
    /// Check the session's persisted HEAD out into the caller's `cwd`.
    pub(super) restore_code: bool,
}
impl AttachPolicy {
    pub(super) fn resolve(
        op: AttachOperation,
        meta: Option<&acp::Meta>,
        agent_restore_code: bool,
    ) -> Self {
        let explicit_restore_code = meta
            .and_then(|m| m.get("fuigo/restore_code"))
            .and_then(|v| v.as_bool());
        match op {
            AttachOperation::Load => Self {
                no_replay: parse_no_replay(meta),
                restore_code: explicit_restore_code.unwrap_or(agent_restore_code),
            },
            AttachOperation::Resume => Self {
                no_replay: true,
                restore_code: false,
            },
        }
    }
}
/// Client-supplied routing an attach's replay must echo: the `fuigo/persist` blob, the leader unicast target, and the reconnect cursor.
/// All ride the load request's `_meta`.
pub(super) struct ReplayRouting<'a> {
    pub(super) persist_data: Option<&'a serde_json::Value>,
    pub(super) target_client_id: Option<&'a serde_json::Value>,
    pub(super) cursor: Option<&'a str>,
    pub(super) pager: Option<&'a serde_json::Value>,
    pub(super) has_history: bool,
}
/// The workspace a session runs in, with its MCP servers already merged.
struct SessionWorkspace {
    cwd: AbsPathBuf,
    remote_settings: Option<crate::util::config::RemoteSettings>,
    initial_client_mcp_servers: crate::session::managed_mcp::ClientMcpSeed,
    mcp_servers: Vec<acp::McpServer>,
    mcp_meta_config_map: McpMetaConfigMap,
    /// The set the merge used, for the spawn; `None` when a resident session's own set was used.
    plugins: Option<SessionPlugins>,
}
/// The leader-minted connection id stamped into a session request's `_meta`; `None` outside the leader.
pub(crate) fn leader_connection_id(meta: Option<&acp::Meta>) -> Option<u64> {
    meta.and_then(|m| m.get(crate::leader::protocol::LEADER_CONNECTION_ID_KEY))
        .and_then(|v| v.as_u64())
}
/// The leader's ownership verdict stamped into a typed request's `_meta` (`self`, `other` or `none`); `None` when unstamped.
fn owner_state_in_meta(meta: Option<&acp::Meta>) -> Option<&str> {
    meta.and_then(|m| m.get(crate::leader::protocol::LEADER_OWNER_STATE_KEY)).and_then(|v| v.as_str())
}
/// What a foreign cold load keeps of its request: the routing of its own replay and nothing that configures the session.
const FOREIGN_COLD_LOAD_KEEPS: [&str; 7] = [
    crate::leader::protocol::LEADER_CONNECTION_ID_KEY,
    crate::leader::protocol::LEADER_FOREIGN_DRIVER_KEY,
    "fuigo/leaderClientId",
    "fuigo/persist",
    "cursor",
    "noReplay",
    crate::leader::protocol::PAGER_REPLAY_META,
];
/// A load the leader flagged foreign that has to start the session itself must not apply what the loader asked for: its MCP
/// servers and every `_meta` key but the replay routing are dropped, so the session starts from its saved config and defaults.
pub(super) fn sanitize_foreign_cold_attach(arguments: &mut acp::LoadSessionRequest) {
    arguments.mcp_servers.clear();
    if let Some(meta) = arguments.meta.as_mut() {
        meta.retain(|key, _| FOREIGN_COLD_LOAD_KEEPS.contains(&key.as_str()));
    }
}
fn session_info_for(session_id: &acp::SessionId, cwd: &AbsPathBuf) -> SessionInfo {
    SessionInfo {
        id: session_id.clone(),
        cwd: cwd.key(),
    }
}
/// P172 (D1): the session-folder TTL sweep runs once per process, from the first `session/new` or attach, so it always
/// knows which session folder is this process's live one. The liveness bump runs on every call, before the sweep and
/// before this session is loaded: another process's sweep may be judging the folder right now, and it only sees mtimes.
/// Fails when another process's sweep has held the session past the limit (it is stuck mid-removal), or when nothing in
/// an idle session can be marked (P178: a sweep could then remove it while it loads).
///
/// P176: the caller holds the returned mark until the session's actor holds `turn_owner.lock`
/// (`spawn_and_register_session` returns only after that), so no sweep can remove the session while it loads, however
/// long the load is suspended.
async fn spawn_session_sweep(
    session_info: &SessionInfo,
) -> Result<crate::session::persistence::LiveMark, acp::Error> {
    use crate::session::persistence;
    let live_session_dir = persistence::session_dir(session_info);
    let mark = persistence::mark_session_live(&live_session_dir)
        .await
        .map_err(persistence::MarkLiveError::into_acp_error)?;
    if persistence::session_sweep_done() {
        return Ok(mark);
    }
    tokio::task::spawn_blocking(move || {
        persistence::cleanup_stale_sessions(&live_session_dir);
    });
    Ok(mark)
}
/// 1.0.30 P30-DIRECT: this process's hold on the session's writer lock for the rest of the open (the session's actor
/// takes its own for the session's life, see `spawn_session_on_thread`). A session open for writing in another process
/// (a direct-mode window, or the shared leader) is refused with [`crate::session::session_writer_lock::HELD_ELSEWHERE`].
async fn acquire_session_writer_lock(
    session_info: &SessionInfo,
) -> Result<Option<crate::session::session_writer_lock::SessionWriterLock>, acp::Error> {
    crate::session::session_writer_lock::acquire(&crate::session::persistence::session_dir(session_info))
        .await
        .map_err(crate::session::session_writer_lock::HeldElsewhere::into_acp_error)
}
fn log_session_started(
    session_id: &acp::SessionId,
    kind: SessionStartKind,
    setup_duration: std::time::Duration,
    restored_from_disk: bool,
) {
    fuigo_telemetry::session_ctx::log_session_event(
        crate::agent::session_metrics::SessionStarted::new(
            session_id.0.to_string(),
            kind,
            setup_duration,
            restored_from_disk,
        ),
    );
}
/// The four mode ids `session/set_mode` accepts, as the `available` list a session response advertises.
pub(super) fn advertised_available_modes() -> Vec<acp::SessionMode> {
    use fuigo_tools::types::{BROWSER_USE_MODE_ID, SessionMode};
    vec![
        acp::SessionMode::new(SessionMode::Default.as_id(), "Default"),
        acp::SessionMode::new(SessionMode::Plan.as_id(), "Plan"),
        acp::SessionMode::new(SessionMode::Ask.as_id(), "Ask"),
        acp::SessionMode::new(BROWSER_USE_MODE_ID, "Browser"),
    ]
}
/// Request `_meta` `true` asks the load to restore the session's stored approval mode; the response
/// `_meta` names the mode the session then runs in (`ask`, `auto` or `always-approve`).
const RESTORE_PERMISSION_MODE_META: &str = "fuigo/restorePermissionMode";
/// Response `_meta` `true`: this load re-parks a plan review after the response, so the client holds its queued prompts
/// until the review arrives or `PlanReviewEnded` says none will.
const PLAN_REVIEW_RESTORING_META: &str = "fuigo/planReviewRestoring";
/// Request `_meta` `true`: the request's mode is a command-line flag, so the session stores it.
pub(super) const PERMISSION_MODE_FROM_CLI_META: &str = "fuigo/permissionModeFromCli";
const MODE_ACK_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);
/// A resident session's effective approval mode, asked through its actor behind every mode change
/// queued before it. `None`: the actor did not answer within the budget.
async fn permission_mode_barrier(
    handle: &crate::session::SessionHandle,
    budget: std::time::Duration,
) -> Option<&'static str> {
    let (respond_to, rx) = tokio::sync::oneshot::channel();
    handle
        .cmd_tx
        .send(SessionCommand::GetPermissionMode { respond_to })
        .ok()?;
    tokio::time::timeout(budget, rx).await.ok()?.ok()
}
impl MvpAgent {
    /// A fork's copy runs the mode its source runs at fork time. `source` is the session actually
    /// copied (after any restored-child remap). A resident source is asked through its actor and the child's copied
    /// summary gets the answer; when the actor does not answer, the child gets `ask`, never the source's disk marker. A
    /// source that is not resident keeps the copied marker, which its last actor wrote.
    pub(crate) async fn stamp_fork_permission_mode(
        &self,
        source: &str,
        child: &crate::session::info::Info,
    ) -> std::io::Result<()> {
        let Some(handle) = self.resident_handle(&acp::SessionId::new(source)) else {
            return Ok(());
        };
        let mode = permission_mode_barrier(&handle, MODE_ACK_BUDGET)
            .await
            .unwrap_or("ask");
        crate::session::persistence::write_permission_mode_marker(child, mode).await
    }
    /// A fork child whose mode [`Self::stamp_fork_permission_mode`] could not store is removed,
    /// never left with the marker it copied from its source. The caller releases its own claim on the child first. Returns
    /// the error the caller reports to the client: `stamp_error`, and why the child could not be removed.
    pub(crate) async fn remove_unstamped_fork(
        &self,
        child: &crate::session::info::Info,
        stamp_error: &std::io::Error,
    ) -> acp::Error {
        let removal = crate::session::persistence::delete_unstamped_fork(child).await;
        let mut message = format!("could not store the fork's approval mode: {stamp_error}");
        if let Err(e) = removal {
            tracing::warn!(session = %child.id.0, "could not remove a fork whose approval mode was not stored: {e}");
            message.push_str(&format!(
                "; the copy {} could not be removed ({e}): delete it before resuming it",
                child.id.0
            ));
        }
        crate::acp_error::internal_error(message)
    }
    /// `modes` for a session response: the four supported ids plus the mode the session is in now.
    ///
    /// A resident session answers from its live plan tracker and prompt mode (shared Arcs on the handle, so a session
    /// that is mid-turn is never waited on). With no resident session, the persisted plan state decides (prompt mode and
    /// browser mode are not persisted), else `default`.
    pub(super) fn advertised_session_modes(
        &self,
        session_id: &acp::SessionId,
        persisted_plan: Option<crate::session::plan_mode::PlanModeState>,
    ) -> acp::SessionModeState {
        use crate::session::acp_session::advertised_mode_id;
        use crate::session::plan_mode::{PlanModeState, PromptMode};
        let current = match self.resident_handle(session_id) {
            Some(handle) => {
                let (plan, browser) = {
                    let tracker = handle.plan_mode.lock();
                    (tracker.state(), tracker.browser_use())
                };
                let prompt = *handle.current_prompt_mode.lock();
                advertised_mode_id(plan, prompt, browser)
            }
            // Browser mode is live state only: a cold session is never in it.
            None => advertised_mode_id(
                persisted_plan.unwrap_or(PlanModeState::Inactive),
                PromptMode::Agent,
                false,
            ),
        };
        acp::SessionModeState::new(current, advertised_available_modes())
    }
    /// Read this client's capabilities, falling back to the agent's own state where the request says nothing.
    fn resolve_client_caps(
        &self,
        meta: Option<&acp::Meta>,
        init: &acp::InitializeRequest,
    ) -> ClientCaps {
        let (terminal, fs_read, fs_write) = Self::resolve_client_io_caps(meta, init);
        ClientCaps {
            code_nav: meta
                .and_then(|m| m.get("codeNavEnabled"))
                .and_then(|v| v.as_bool())
                .unwrap_or_else(|| self.code_nav_enabled.get()),
            terminal,
            fs_read,
            fs_write,
        }
    }
    /// Resolve the workspace both pipelines run in.
    /// Folder trust is recorded before the MCP merge so an untrusted workspace's repo-local servers are dropped before anything spawns against them.
    async fn resolve_workspace(
        &self,
        cwd: &std::path::Path,
        client_mcp_servers: Vec<acp::McpServer>,
        meta: Option<&acp::Meta>,
        resident: Option<crate::session::LivePluginRegistry>,
    ) -> Result<SessionWorkspace, acp::Error> {
        // A listed session reports its folder as a key; a plain path decodes to itself.
        let cwd = cwd.to_str().map_or_else(|| cwd.to_path_buf(), fuigo_paths::path_from_key);
        let cwd = AbsPathBuf::new(cwd)
            .map_err(|e| crate::acp_error::invalid_params(e.to_string()))?;
        let remote_settings = self.cfg.borrow().remote_settings.clone();
        folder_trust::resolve_and_record(cwd.as_path(), remote_settings.as_ref(), false);
        let (initial_client_mcp_servers, mcp_servers, plugins) = self
            .resolve_mcp_servers(
                client_mcp_servers,
                cwd.as_path(),
                parse_session_plugin_dirs(meta),
                resident,
            )
            .await?;
        Ok(SessionWorkspace {
            cwd,
            remote_settings,
            initial_client_mcp_servers,
            mcp_servers,
            mcp_meta_config_map: parse_mcp_meta_config(meta),
            plugins,
        })
    }
    /// Start the relay mirror for a session and forward its connection state to the client.
    /// Returns `None` when relay is not configured.
    pub(super) fn start_relay_sync(
        &self,
        session_id: &acp::SessionId,
        session_info: &crate::session::info::Info,
    ) -> Option<crate::relay::RelaySync> {
        let sync = self.create_relay_sync(&session_id.0, session_info)?;
        Self::spawn_relay_state_forwarder(
            sync.subscribe_state(),
            sync.session_id().to_owned(),
            self.gateway.clone(),
        );
        Some(sync)
    }
    /// Where generated titles are pushed, suppressed for ZDR teams.
    fn registry_title_sync(
        &self,
    ) -> Option<crate::session::persistence::RegistryGeneratedTitleSync> {
        self.session_registry_client().map(|client| {
            crate::session::persistence::RegistryGeneratedTitleSync {
                client,
                suppress_for_zdr: self
                    .auth_manager
                    .current_or_expired()
                    .is_some_and(|a| a.is_zdr_team()),
            }
        })
    }
}
impl MvpAgent {
    pub(super) async fn new_session_inner(
        &self,
        arguments: acp::NewSessionRequest,
    ) -> Result<acp::NewSessionResponse, acp::Error> {
        // P136: every refusal this session's setup records belongs to it, and only those are announced to it.
        let notice_scope = fuigo_config::key_naming::NoticeScope::new();
        // P138 d-2: the scope is closed however the setup ends (an error before it announced, or the request being
        // dropped), so failing `session/new` calls cannot pile up open scopes and push a live one out.
        let _closer = notice_scope.close_on_drop();
        let resp = notice_scope
            .scoped(self.new_session_in_scope(arguments, notice_scope))
            .await?;
        Ok(resp)
    }
    /// Leader mode: only the session's owner may change its mode, model or config (the same rule as yolo/auto). The leader is
    /// the single authority on ownership and stamps its verdict (`fuigo/leaderOwnerState`, see `leader::drivers`) after
    /// stripping any client-supplied value; the agent keeps no copy of who owns what. A request without the stamp, or one that
    /// is not `self`, changes nothing. Direct mode is unchanged.
    pub(crate) fn ensure_session_owner(&self, meta: Option<&acp::Meta>, what: &str) -> Result<(), acp::Error> {
        self.check_owner_state(owner_state_in_meta(meta), false, what)
    }
    /// Whether a prompt may declare the session's mode (`_meta.mode`): entering or leaving plan mode is a mode change, so in
    /// leader mode only the owner's prompt may (the leader stamps its verdict on every prompt); anybody else's prompt runs in
    /// the session's own mode. Direct mode is unchanged.
    pub(crate) fn may_declare_prompt_mode(&self, meta: Option<&acp::Meta>) -> bool {
        !self.leader_mode || owner_state_in_meta(meta) == Some("self")
    }
    /// As [`Self::ensure_session_owner`], for session admin (close, park, ...): the owner, or anyone when the session has no
    /// live owner (not resident, or its owner left and the grace window is over).
    pub(crate) fn ensure_owner_or_unowned(&self, meta: Option<&acp::Meta>, what: &str) -> Result<(), acp::Error> {
        self.check_owner_state(owner_state_in_meta(meta), true, what)
    }
    /// As [`Self::ensure_session_owner`] / [`Self::ensure_owner_or_unowned`] for an extension request or notification, whose
    /// stamp rides in the top level of its params.
    pub(crate) fn ensure_owner_ext(&self, raw_params: &str, allow_unowned: bool, what: &str) -> Result<(), acp::Error> {
        if !self.leader_mode {
            return Ok(());
        }
        let state = serde_json::from_str::<serde_json::Value>(raw_params).ok().and_then(|v| {
            v.get(crate::leader::protocol::LEADER_OWNER_STATE_KEY).and_then(|s| s.as_str()).map(str::to_owned)
        });
        self.check_owner_state(state.as_deref(), allow_unowned, what)
    }
    fn check_owner_state(&self, state: Option<&str>, allow_unowned: bool, what: &str) -> Result<(), acp::Error> {
        if !self.leader_mode {
            return Ok(());
        }
        match state {
            Some("self") => return Ok(()),
            Some("none") if allow_unowned => return Ok(()),
            _ => {}
        }
        tracing::warn!(what, "ignoring a session change from a connection that does not own the session");
        Err(crate::acp_error::invalid_request(
            "this session is driven by another client; only the driving client can change it",
        ))
    }
    /// 1.0.36 item a (§5): a leader never runs a session under a launch policy; a request carrying the key is refused.
    fn refuse_policy_claim_on_leader(&self, claim: &launch_policy::SessionPolicyClaim) -> Result<(), acp::Error> {
        if self.leader_mode && !claim.is_empty() {
            return Err(launch_policy::route_refused(
                claim.path.as_deref().unwrap_or_default(),
                "a leader does not run sessions under a launch policy; use a --no-leader process",
            )
            .into_acp_error());
        }
        Ok(())
    }
    async fn new_session_in_scope(
        &self,
        arguments: acp::NewSessionRequest,
        notice_scope: fuigo_config::key_naming::NoticeScope,
    ) -> Result<acp::NewSessionResponse, acp::Error> {
        let session_started_at = std::time::Instant::now();
        reject_chat_kind_without_feature(arguments.meta.as_ref())?;
        let policy_claim = launch_policy::SessionPolicyClaim::from_meta(arguments.meta.as_ref())
            .map_err(launch_policy::PolicyError::into_acp_error)?;
        self.refuse_policy_claim_on_leader(&policy_claim)?;
        // P70: metadata only. The ACP request's derived `Debug` prints every MCP server's headers and env values,
        // which routinely carry credentials (and `_meta` is client-defined).
        tracing::debug!(
            cwd = %arguments.cwd.display(),
            mcp_servers = arguments.mcp_servers.len(),
            has_meta = arguments.meta.is_some(),
            "Received new session request"
        );
        let init = self.initialize_request.get().ok_or_else(|| {
            crate::acp_error::invalid_params("initialize must be called before new_session")
        })?;
        self.seed_client_config_auth_if_available();
        self.spawn_settings_reapply();
        let SessionWorkspace {
            cwd,
            remote_settings,
            initial_client_mcp_servers,
            mcp_servers,
            mcp_meta_config_map,
            plugins,
        } = self
            .resolve_workspace(
                &arguments.cwd,
                arguments.mcp_servers,
                arguments.meta.as_ref(),
                None,
            )
            .await?;
        let display_connection = leader_connection_id(arguments.meta.as_ref());
        let client_session_id = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("sessionId"))
            .and_then(|v| v.as_str());
        let client_session_kind = parse_client_session_kind(arguments.meta.as_ref())?;
        let is_headless = client_session_kind.as_deref() == Some("headless");
        let custom_model_id = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("modelId").and_then(|v| v.as_str()))
            .filter(|s| !s.is_empty());
        #[allow(unused_variables)]
        let session_computer_sessions = resolve_session_computer_sessions(arguments.meta.as_ref())?;
        let is_chat_kind =
            ChatKindClaim::from_meta(arguments.meta.as_ref()).declared() == SessionKind::Chat;
        let session_yolo_mode = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("yoloMode"))
            .and_then(|v| v.as_bool())
            .unwrap_or(self.default_yolo_mode);
        let session_auto_mode = resolve_session_auto_mode(
            arguments.meta.as_ref(),
            self.default_auto_mode,
            session_yolo_mode,
        );
        let session_id = match client_session_id {
            Some(s) => {
                uuid::Uuid::try_parse(s).map_err(|e| {
                    crate::acp_error::invalid_params(format!(
                        "Invalid UUID format for _meta.sessionId '{}': {}",
                        s, e
                    ))
                })?;
                acp::SessionId::new(s.to_string())
            }
            None => acp::SessionId::new(uuid::Uuid::now_v7().to_string()),
        };
        // 1.0.36 item a: the client's launch policy file, verified against its hash and pinned (`None`: ungoverned).
        let session_policy =
            launch_policy::resolve_session_claim(&policy_claim, Some(session_id.0.as_ref()), None)
                .map_err(launch_policy::PolicyError::into_acp_error)?;
        // P148: until its startup notes are announced (or this setup ends), a sibling's trust grant leaves this
        // session's notes to that announcement.
        let _announcing = SessionAnnouncing::enter(&self.sessions_announcing, &session_id, notice_scope);
        let mut session_timer = crate::instrumentation_timer!("session.new_session");
        session_timer.with_field("session_id", session_id.0.as_ref());
        session_timer.with_field("cwd", cwd.as_str());
        let client_identifier = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("clientIdentifier"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| {
                self.initialize_request
                    .get()
                    .and_then(|req| req.meta.as_ref())
                    .and_then(|m| m.get("clientIdentifier"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
            });
        let session_info = session_info_for(&session_id, &cwd);
        // P30-DIRECT: a session another process has open is refused here, before this open writes into its folder.
        let _writer_lock = acquire_session_writer_lock(&session_info).await?;
        let _live_mark = spawn_session_sweep(&session_info).await?;
        let mut model_agent_type: Option<String> = None;
        let mut model_agent_type_inferred = false;
        let mut session_sampling_override: Option<SamplingConfig> = None;
        let mut disallowed_custom: Option<String> = None;
        // `_meta.modelId` or the user's own default, when the catalog does not name it (yet).
        let mut unlisted_model: Option<String> = None;
        let session_initial_model = chat_initial_model(is_chat_kind, custom_model_id);
        let build_custom_model_id = if is_chat_kind { None } else { custom_model_id };
        let leader_default = self.leader_mode && arguments.meta.as_ref()
            .is_some_and(|meta| meta.contains_key(crate::leader::protocol::LEADER_DEFAULT_MODEL_KEY));
        let client_named = build_custom_model_id.is_some() && !leader_default;
        let campaign_nudge = if is_chat_kind || client_named {
            None
        } else {
            crate::util::config::campaign_driven_models_default().filter(|c| {
                build_custom_model_id.is_none()
                    || build_custom_model_id == c.pre_campaign.as_deref()
                    || build_custom_model_id == Some(c.value.as_str())
            })
        };
        let campaign_nudged = campaign_nudge.is_some();
        if let Some(c) = &campaign_nudge {
            tracing::info!(
                model = %c.value,
                requested = ?custom_model_id,
                "new_session: applying campaign-driven default model"
            );
        }
        let build_custom_model_id: Option<String> = campaign_nudge
            .map(|c| c.value)
            .or_else(|| build_custom_model_id.map(str::to_owned));
        let resolved_custom_model = build_custom_model_id
            .as_deref()
            .and_then(|custom_model| match self
                .resolve_asked_model(&acp::ModelId::new(custom_model))
            {
                Ok(model) if model.info.user_selectable => {
                    model_agent_type = Some(model.info().agent_type.clone());
                    model_agent_type_inferred = model.info().agent_type_inferred;
                    let origin_client = self
                        .origin_client_info_from_meta(arguments.meta.as_ref());
                    session_sampling_override = Some(
                        self.prepare_sampling_config_for_model(&model, origin_client),
                    );
                    Some(custom_model)
                }
                Ok(_) => {
                    tracing::warn!(
                        requested_model = custom_model,
                        "Requested model not allowed by allowed_models"
                    );
                    if client_named {
                        unlisted_model = Some(custom_model.to_string());
                    } else if !campaign_nudged {
                        disallowed_custom = Some(custom_model.to_string());
                    }
                    None
                }
                Err(_) => {
                    tracing::warn!(
                        requested_model = custom_model,
                        "Requested model not found in the current list"
                    );
                    if !campaign_nudged {
                        unlisted_model = Some(custom_model.to_string());
                    }
                    None
                }
            });
        if custom_model_id.is_none() && !is_chat_kind {
            unlisted_model = self.models_manager.unlisted_default_model();
        }
        if model_agent_type.is_none()
            && custom_model_id.is_none()
            && let Ok(default_model) =
                self.resolve_model_id(&self.models_manager.current_model_id())
        {
            model_agent_type = Some(default_model.info().agent_type.clone());
            model_agent_type_inferred = default_model.info().agent_type_inferred;
        } else if model_agent_type.is_none() && custom_model_id.is_some() {
            tracing::debug!(
                custom_model = ?custom_model_id,
                current_model_id = %self.models_manager.current_model_id().0,
                "Skipping current_model_id agent_type fallback: custom model was requested, \
                 avoiding cross-client agent_type contamination in leader mode"
            );
        }
        let origin_client = self.origin_client_info_from_meta(arguments.meta.as_ref());
        let mut session_sampling = session_sampling_override.unwrap_or_else(|| {
            self.resolve_sampling_config_for_model(
                &self.models_manager.current_model_id(),
                origin_client.clone(),
            )
        });
        let effort_route = split_new_session_effort(
            resolved_custom_model,
            resolve_new_session_effort_hint(
                parse_reasoning_effort_meta(arguments.meta.as_ref()),
                self.models_manager.current_reasoning_effort(),
            ),
        );
        let spawn_effort = match effort_route {
            NewSessionEffort::Spawn(effort) => Some(effort),
            NewSessionEffort::Switch(_) | NewSessionEffort::None => None,
        };
        self.models_manager.apply_supported_effort(
            &mut session_sampling,
            spawn_effort.or_else(|| self.models_manager.current_reasoning_effort()),
            &session_id,
            EffortTarget::SummaryClient,
        );
        spawn_sampler_transport_prewarm(&session_sampling.base_url);
        let (summary_client, summary_model) = self.build_summary_client(&session_sampling)?;
        let relay_sync = self.start_relay_sync(&session_id, &session_info);
        let model_id = match &session_initial_model {
            Some(chat_model) => acp::ModelId::new(chat_model.clone()),
            None => resolved_custom_model
                .map(|id| {
                    let variant = self.models_manager.effort_variant(id);
                    variant.map_or_else(|| acp::ModelId::new(id), |(parent, _)| parent)
                })
                .unwrap_or_else(|| self.models_manager.current_model_id()),
        };
        let session_model_id = model_id.clone();
        // F5 (design §5.5): `session/new` claims the writer at the start of setup with the waiting claim, chat kind
        // included, before the persistence task exists. A fresh id has nothing to wait for; a reused id still closing
        // here waits up to 10 s, then `still closing`. The task gets a clone and the claim moves into the actor at spawn.
        let new_session_writer = crate::session::session_writer_lock::claim_writer(
            &session_id.0,
            crate::session::persistence::session_dir(&session_info),
        )
        .await?;
        // Reject before init_session writes a pending policy for a retryable session ID.
        if self.auth_method_id.load().is_none() {
            return Err(crate::acp_error::auth_required("no auth method id provided"));
        }
        let persistence = if is_chat_kind {
            crate::session::persistence::PersistenceHandle::noop()
        } else {
            let _timer = crate::instrumentation_timer!("session.persistence_init");
            let registry_title_sync = self.registry_title_sync();
            // Read the policy before the call: a `cfg.borrow()` inside the argument list would be
            // held across the `.await` below.
            let title_policy = self
                .cfg
                .borrow()
                .session
                .title_policy
                .unwrap_or_default()
                .for_attachment(
                    startup_hints_from_meta(arguments.meta.as_ref(), init.meta.as_ref())
                        .non_interactive,
                );
            crate::session::persistence::new(
                &session_info,
                // The model asked for, not the one that stands in: a copy made and the next load ask for it again.
                unlisted_model
                    .as_ref()
                    .map_or(model_id, |model| acp::ModelId::new(model.clone())),
                client_named,
                crate::session::persistence::SessionDeps {
                    sampling_client: summary_client,
                    storage_mode: self.storage_mode.get(),
                    auth_manager: Some(self.auth_manager.clone()),
                    relay_sync,
                    gateway: Some(self.gateway.clone()),
                    session_summary_model: summary_model,
                    title_policy,
                    registry_title_sync,
                    search_index: self.search_index_cell(),
                    session_kind: client_session_kind,
                },
                new_session_writer.clone(),
            )
            .await
            .map_err(|e| crate::session::persistence::io_error_to_acp(&e))?
        };
        if !is_chat_kind && let Some(policy) = &session_policy {
            crate::session::persistence::write_permission_policy_marker(&session_info, policy.binding())
                .await
                .map_err(|e| crate::session::persistence::io_error_to_acp(&e))?;
        }
        self.set_turn_number(&session_id, 0u64);
        let chat_history = vec![];
        let ClientCaps {
            code_nav: client_code_nav_enabled,
            terminal: client_terminal,
            fs_read: client_fs_read,
            fs_write: client_fs_write,
        } = self.resolve_client_caps(arguments.meta.as_ref(), init);
        // Before the spawn, which saves the session's model unless it stands in.
        if client_named && let Some(id) = custom_model_id {
            self.require_session_model(&session_id, &acp::ModelId::new(id));
        } else {
            self.set_stands_in(&session_id, unlisted_model.is_some());
        }
        let start_pick = unlisted_model.map(|model| {
            self.register_model_pick(
                &session_id,
                &acp::ModelId::new(model),
                // The session outlives the client that started it, and so does its model.
                None,
                client_named,
                None,
            )
        });
        let spawn_res = {
            let mut timer = crate::instrumentation_timer!("session.spawn_session_actor");
            timer.with_field("session_id", session_id.0.as_ref());
            let spawn_opts = if is_chat_kind {
                SessionSpawnOptions {
                    launch_policy: session_policy.clone(),
                    ..chat_session_spawn_options(
                        session_info.clone(),
                        cwd.clone(),
                        arguments.meta.as_ref(),
                        model_agent_type.as_deref(),
                        session_model_id,
                        session_yolo_mode,
                        new_session_writer,
                    )
                }
            } else {
                SessionSpawnOptions {
                    session_info: session_info.clone(),
                    cwd: cwd.clone(),
                    mcp_servers,
                    initial_client_mcp_servers,
                    mcp_meta_config_map,
                    plugins,
                    persistence,
                    chat_history,
                    rewind_points_file_path: None,
                    initial_total_tokens: 0,
                    origin_client: origin_client.clone(),
                    client_code_nav_enabled,
                    client_terminal,
                    client_fs_read,
                    client_fs_write,
                    envrc: None,
                    persisted_signals: None,
                    persisted_plan_mode: None,
                    persisted_goal_mode: None,
                    persisted_workflow_runs: Vec::new(),
                    persisted_announcement_state: None,
                    session_meta: arguments.meta.as_ref(),
                    model_agent_type: model_agent_type.as_deref(),
                    model_agent_type_inferred,
                    session_model_id,
                    initial_reasoning_effort: spawn_effort,
                    session_yolo_mode,
                    session_auto_mode: session_auto_mode && !session_yolo_mode,
                    prompt_display_cwd: None,
                    is_headless,
                    is_chat_kind: false,
                    launch_policy: session_policy.clone(),
                    session_writer: new_session_writer,
                }
            };
            let mut spawn_timer = crate::instrumentation_timer!("session.spawn");
            spawn_timer.with_field("session_id", session_id.0.as_ref());
            spawn_timer.with_subphase(fuigo_telemetry::startup::Subphase::SessionSpawn);
            self.spawn_and_register_session(init, spawn_opts).await
        };
        spawn_res.inspect_err(|_| self.close_model_pick(&session_id))?;
        tracing::debug!(session_id = %session_id.0, "new_session: spawn_session_actor");
        let bridge_attach = BridgeAttach::NotAttached;
        let product_analytics = self.product_analytics_enabled();
        if product_analytics || fuigo_telemetry::external::is_active() {
            let sid = session_id.0.to_string();
            let ci = client_identifier.clone();
            let cv = self.client_version();
            let cwd_str = cwd.as_str().to_owned();
            let perm = if session_yolo_mode {
                fuigo_telemetry::enums::PermissionMode::AlwaysApprove
            } else if session_auto_mode
                && crate::util::config::auto_permission_mode_enabled_from_disk()
            {
                fuigo_telemetry::enums::PermissionMode::Auto
            } else {
                fuigo_telemetry::enums::PermissionMode::Ask
            };
            tokio::spawn(async move {
                let git = fuigo_telemetry::context::collect_git_context(&cwd_str);
                let ev = fuigo_telemetry::events::SessionNew {
                    session_id: sid,
                    client_identifier: ci,
                    client_version: cv,
                    is_git_repo: git.is_git_repo,
                    permission_mode: perm,
                };
                fuigo_telemetry::session_ctx::log_event_dual(product_analytics, ev);
            });
        }
        if let Some(model_id) = resolved_custom_model {
            let switch_effort = match effort_route {
                NewSessionEffort::Switch(effort) => Some(effort),
                NewSessionEffort::Spawn(_) | NewSessionEffort::None => None,
            };
            let switched = crate::timed!(log: "new_session: set_session_model", {
                crate::agent::handlers::model_switch::apply(
                    self,
                    acp::SetSessionModelRequest::new(session_id.clone(), acp::ModelId::new(model_id)),
                    crate::agent::handlers::model_switch::SwitchEffort::Set(switch_effort),
                    crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
                    crate::agent::handlers::model_switch::ConfigNotice::Skip,
                    None,
                )
                .await
            });
            match switched {
                Ok(_) => {
                    tracing::debug!(session_id = %session_id.0, "new_session: set_session_model")
                }
                Err(err) => {
                    tracing::warn!(
                        session_id = %session_id.0,
                        error = ?err,
                        requested_effort = ?switch_effort,
                        "new_session: set_session_model failed; session keeps spawn defaults"
                    )
                }
            }
        }
        self.prewarm_final_model_base_url(
            &session_id,
            &session_sampling.base_url,
            origin_client.clone(),
        );
        self.ensure_catalog_drop_watcher();
        if let Some(requested) = disallowed_custom {
            let current = self.models_manager.current_model_id();
            let by = if crate::agent::models::effective_allowlist(&self.cfg.borrow()).is_fleet() {
                "your organization's policy (requirements.toml allowed_models)"
            } else {
                "your allowed_models setting"
            };
            let reason = format!(
                "\"{requested}\" isn't allowed by {by}, so this session is using \"{}\".",
                current.0
            );
            self.send_model_auto_switched(
                &session_id,
                &acp::ModelId::new(requested),
                &current,
                &reason,
            )
            .await;
        }
        let indexed_roots = self.indexed_roots_for(cwd.as_path());
        let (git_root, is_git_repo, discovery_failed) =
            match fuigo_workspace::session::git::discover_git_root(cwd.as_path()) {
                GitDiscoveryResult::Found(root) => {
                    let root_str = root.to_string_lossy().trim_end_matches('/').to_string();
                    (Some(root_str), true, false)
                }
                GitDiscoveryResult::NotARepo => {
                    tracing::debug!("new_session: not a git repository");
                    (None, false, false)
                }
                GitDiscoveryResult::DiscoveryFailed(e) => {
                    tracing::warn!(
                        error = %e,
                        cwd = %cwd.as_str(),
                        "new_session: git repo discovery failed unexpectedly"
                    );
                    (None, false, true)
                }
            };
        let (show_non_git_warning, feedback_enabled) = {
            let cfg = self.cfg.borrow();
            let show_non_git_warning = !is_git_repo
                && !discovery_failed
                && cfg
                    .remote_settings
                    .as_ref()
                    .and_then(|s| s.non_git_warning)
                    .unwrap_or(cfg.features.non_git_warning);
            let feedback_enabled = cfg.is_feedback_enabled();
            (show_non_git_warning, feedback_enabled)
        };
        fuigo_telemetry::unified_log::info(
            "session created",
            Some(session_id.0.as_ref()),
            Some(serde_json::json!({"cwd": cwd.as_str()})),
        );
        let models = if is_chat_kind {
            chat_new_session_model_state(
                self.chat_modes.model_state().await,
                session_initial_model.filter(|_| matches!(bridge_attach, BridgeAttach::Spawned)),
            )
        } else {
            self.session_model_state(&session_id).await
        };
        let handle = self.session_handle_waiting_for_load(&session_id).await;
        let applied_tool_overrides = new_session_tool_overrides_echo(
            handle.as_ref(),
            &session_id,
            resolved_custom_model.is_none(),
        )
        .await;
        let mut meta = serde_json::json!({
            "currentWorkingDirectory": cwd.as_str().to_owned(),
            "codebaseIndexed": indexed_roots,
            "isGitRepo": is_git_repo,
            "gitRoot": git_root,
            "showNonGitWarning": show_non_git_warning,
            "feedbackEnabled": feedback_enabled,
        });
        if let Some(obj) = meta.as_object_mut() {
            self.insert_session_config_meta(
                obj,
                &session_id,
                cwd.as_str().to_owned(),
                None,
                &models,
            );
            if let Some(handle) = handle {
                obj.insert("fuigo/agentProfile".into(), serde_json::json!(handle.agent_name));
                obj.insert("fuigo/tools".into(), serde_json::json!(&*handle.agent_tools));
            }
            insert_applied_tool_overrides(obj, applied_tool_overrides.as_ref());
            if let Some(ack) =
                launch_policy::session_ack(session_policy.as_ref().map(|p| p.sha256.as_str()))
            {
                obj.insert(launch_policy::META_ACK.to_owned(), ack);
            }
        }
        self.attach_status_line(&session_id, arguments.meta.as_ref(), init);
        self.attach_user_message_echo(&session_id, arguments.meta.as_ref(), init);
        self.announce_config_notices(&session_id, notice_scope).await;
        drop(_announcing);
        // P148: after the start's notes are announced and its notice scope is closed. A client that grants at once
        // would otherwise reload the project while the scope is open, and the session's own reload would add a
        // second copy of a note the grant also sends.
        self.maybe_spawn_interactive_trust_prompt(
            &session_id,
            cwd.as_path(),
            remote_settings.as_ref(),
        );
        log_session_started(
            &session_id,
            SessionStartKind::New,
            session_started_at.elapsed(),
            false,
        );
        let config_options = self.acp_config_options(Some(&session_id), &models);
        let modes = self.advertised_session_modes(&session_id, None);
        self.display_clients
            .borrow_mut()
            .attached(display_connection, &session_id.0);
        // Last, so its answer (a model change or a notice) comes after this one.
        if let Some(pick) = start_pick {
            let effort = resolve_new_session_effort_hint(
                parse_reasoning_effort_meta(arguments.meta.as_ref()),
                self.models_manager.current_reasoning_effort(),
            );
            self.run_start_pick(session_id.clone(), pick, StartPick::New(effort));
        }
        Ok(acp::NewSessionResponse::new(session_id)
            .modes(Some(modes))
            .models(Some(models))
            .config_options(Some(config_options))
            .meta(meta.as_object().cloned()))
    }
    pub(super) async fn load_session_inner(
        &self,
        arguments: acp::LoadSessionRequest,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        self.attach_session(arguments, AttachOperation::Load).await
    }
    /// True when the leader flagged this load/resume as targeting a session somebody else owns (a live client, the relay within
    /// its lease, a departed owner's grace window, or a load of it still in flight). The leader's flag is trusted as it
    /// stands, whether or not the session is resident here (it may be evicted, or owned through the relay).
    pub(super) fn is_foreign_attach(&self, arguments: &acp::LoadSessionRequest) -> bool {
        self.is_foreign_driver_meta(arguments.meta.as_ref())
    }
    /// [`Self::is_foreign_attach`] on a request's `_meta`.
    pub(super) fn is_foreign_driver_meta(&self, meta: Option<&acp::Meta>) -> bool {
        self.leader_mode
            && meta
                .and_then(|m| m.get(crate::leader::protocol::LEADER_FOREIGN_DRIVER_KEY))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
    }
    /// Record that `conn` is loading `session_id`; the mark is removed when the returned guard drops (success, error or cancel).
    pub(super) fn mark_session_loading(&self, session_id: &acp::SessionId, conn: Option<u64>) -> SessionLoaderMark<'_> {
        self.session_loaders
            .borrow_mut()
            .entry(session_id.0.to_string())
            .or_default()
            .push(conn);
        SessionLoaderMark { agent: self, session_id: session_id.0.to_string(), conn }
    }
    /// Wait (bounded) until the connection `conn` has no `session/load` or `resume` of `session_id` in flight. A request
    /// pipelined right behind its own connection's load waits for the whole load, not only for the session to turn resident.
    pub(crate) async fn wait_for_own_session_loads(&self, session_id: &acp::SessionId, conn: Option<u64>) {
        let Some(conn) = conn else { return };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let notified = self.loader_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let loading = self
                .session_loaders
                .borrow()
                .get(session_id.0.as_ref())
                .is_some_and(|marks| marks.contains(&Some(conn)));
            if !loading {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                tracing::warn!(session_id = %session_id.0, "timed out waiting for the connection's own session/load");
                return;
            }
        }
    }
    /// Resident reconnect: replace the session's MCP servers (and the attaching client's startup hints) from the loader's request.
    /// A foreign attach (another live connection drives the session) keeps the session's existing MCP servers: the loader must
    /// not steer a session it does not drive or change whether its owner can answer questions.
    pub(super) fn apply_resident_attach_mcp(
        &self,
        session_id: &acp::SessionId,
        foreign_attach: bool,
        initial_client_mcp_servers: crate::session::managed_mcp::ClientMcpSeed,
        mcp_servers: Vec<acp::McpServer>,
        attach_hints: Option<crate::session::StartupHints>,
    ) {
        if foreign_attach {
            return;
        }
        self.with_resident_mut(session_id, |handle| {
            let _ = handle.cmd_tx.send(SessionCommand::SetClientMcpSeed {
                seed: initial_client_mcp_servers.clone(),
            });
            handle.initial_client_mcp_servers = initial_client_mcp_servers;
            if let Some(hints) = attach_hints {
                let _ = handle
                    .cmd_tx
                    .send(crate::session::SessionCommand::UpdateAttachPolicy {
                        startup_hints: Box::new(hints),
                    });
            }
            let (tx, _rx) = tokio::sync::oneshot::channel();
            let _ = handle.cmd_tx.send(SessionCommand::UpdateMcpServers {
                mcp_servers,
                respond_to: tx,
            });
        });
    }
    /// Resident reconnect: replace the session's system prompt override and client hooks from the loader's `_meta`.
    /// A foreign attach keeps both as they are (under yolo, a hook or prompt from another window would steer this session).
    pub(super) fn apply_attach_prompt_and_hooks(
        &self,
        session_id: &acp::SessionId,
        request_meta: Option<&acp::Meta>,
        init_meta: Option<&acp::Meta>,
        foreign_attach: bool,
    ) {
        if foreign_attach {
            tracing::warn!(
                session_id = %session_id.0,
                "foreign session load: keeping the session's system prompt and client hooks"
            );
            return;
        }
        if let Some(handle) = self.resident_handle(session_id) {
            enqueue_replace_system_prompt_override(&handle.cmd_tx, request_meta, init_meta);
        }
        if let Some(hooks) = crate::extensions::hooks::reconnect_client_hooks(request_meta)
            && let Some(handle) = self.resident_handle(session_id)
        {
            handle.set_client_hooks(hooks);
        }
    }
    async fn attach_session(
        &self,
        mut arguments: acp::LoadSessionRequest,
        op: AttachOperation,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        // P136: as for `session/new`, the refusals this load records are this session's.
        let notice_scope = fuigo_config::key_naming::NoticeScope::new();
        // P138 d-2: see `new_session_inner`.
        let _closer = notice_scope.close_on_drop();
        // F5: the load's readers of `updates.jsonl` share one read.
        let _updates_read_once = crate::session::storage::updates_cache::LoadScope::enter();
        let session_id = arguments.session_id.clone();
        // Ownership rule (leader mode): the leader decides who owns a session and flags a load of a session somebody else
        // owns. Such a load attaches (replay, routing) but is neither an owner nor allowed to steer the session: no mode
        // upgrade from `_meta` (yoloMode/autoMode), no replacement of its MCP servers, system prompt or hooks. The agent
        // records no owner: the leader stamps its verdict on every owner-gated request.
        let foreign_attach = self.is_foreign_attach(&arguments);
        let owner = leader_connection_id(arguments.meta.as_ref());
        // Registered in the same synchronous step as the check above, so a request pipelined behind this load waits for it.
        let _loader_mark = self.mark_session_loading(&session_id, owner);
        if foreign_attach {
            tracing::warn!(
                session_id = %session_id.0,
                "session load/resume of a session somebody else owns: mode upgrades and MCP/prompt/hook replacement ignored"
            );
            if !self.is_resident(&session_id) {
                // The owner's cold load may be in flight: let it register the session first, so this load joins it
                // (resident branch, nothing replaced) instead of spawning the session from this loader's request.
                self.wait_for_in_flight_session_load(&session_id).await;
            }
            if !self.is_resident(&session_id) {
                // Nobody loaded it (the owner's load failed or timed out, or the session was evicted): this loader cold-starts
                // it, but from the session's saved config and the defaults, never from its own MCP servers, system prompt,
                // hooks, modes or client capabilities.
                sanitize_foreign_cold_attach(&mut arguments);
            }
        }
        let resp = notice_scope
            .scoped(self.attach_session_in_scope(arguments, op, notice_scope, foreign_attach))
            .await?;
        Ok(resp)
    }
    async fn attach_session_in_scope(
        &self,
        arguments: acp::LoadSessionRequest,
        op: AttachOperation,
        notice_scope: fuigo_config::key_naming::NoticeScope,
        foreign_attach: bool,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        let attach_started_at = std::time::Instant::now();
        let display_connection = leader_connection_id(arguments.meta.as_ref());
        let _load_guard = self.begin_session_load(&arguments.session_id);
        reject_chat_kind_without_feature(arguments.meta.as_ref())?;
        let policy_claim = launch_policy::SessionPolicyClaim::from_meta(arguments.meta.as_ref())
            .map_err(launch_policy::PolicyError::into_acp_error)?;
        self.refuse_policy_claim_on_leader(&policy_claim)?;
        self.sweep_dead_sessions();
        // P70: metadata only, as for `session/new` (MCP headers and env values carry credentials).
        tracing::debug!(
            session_id = %arguments.session_id,
            cwd = %arguments.cwd.display(),
            mcp_servers = arguments.mcp_servers.len(),
            has_meta = arguments.meta.is_some(),
            "Received load session request"
        );
        let init = self.initialize_request.get().ok_or_else(|| {
            crate::acp_error::invalid_params("initialize must be called before load_session")
        })?;
        self.seed_client_config_auth_if_available();
        let persist_data = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/persist"))
            .cloned();
        let target_client_id = arguments
            .meta
            .as_ref()
            .and_then(|m| m.get("fuigo/leaderClientId"))
            .cloned();
        let acp::LoadSessionRequest {
            session_id,
            cwd,
            mcp_servers: client_mcp_servers,
            meta: mut request_meta,
            ..
        } = arguments;
        let policy = AttachPolicy::resolve(op, request_meta.as_ref(), self.restore_code);
        let SessionWorkspace {
            cwd,
            remote_settings,
            initial_client_mcp_servers,
            mcp_servers,
            mcp_meta_config_map,
            plugins,
        } = self
            .resolve_workspace(
                &cwd,
                client_mcp_servers,
                request_meta.as_ref(),
                self.resident_handle(&session_id)
                    .map(|handle| handle.plugin_registry.clone()),
            )
            .await?;
        let mut load_timer = crate::instrumentation_timer!("session.load_session");
        load_timer.with_field("session_id", session_id.0.as_ref());
        load_timer.with_field("cwd", cwd.as_str());
        let git_root = fuigo_workspace::session::git::find_git_root_from_path(cwd.as_path()).ok();
        if let Some(root) = git_root {
            tokio::task::spawn_blocking(move || {
                crate::session::worktree_pool::cleanup_stale_pool_worktrees(Some(&root));
            });
        }
        let session_info = session_info_for(&session_id, &cwd);
        let pinned_local = crate::session::persistence::is_pinned_local_resume(request_meta.as_ref());
        if pinned_local {
            crate::session::persistence::check_pinned_local_resume(&session_info.id.0, &session_info.cwd)
                .map_err(|e| crate::acp_error::invalid_params(e.to_string()))?;
        }
        // P30-DIRECT: a session another process has open is refused here, before this open writes into its folder.
        let _writer_lock = acquire_session_writer_lock(&session_info).await?;
        let _live_mark = spawn_session_sweep(&session_info).await?;
        let session_exists = self.is_resident(&session_id);
        // 1.0.36 item a: a resident session keeps its installed launch policy; the request must name exactly that one.
        if session_exists {
            launch_policy::check_resident_claim(
                &policy_claim,
                launch_policy::session_binding(session_id.0.as_ref()).as_ref(),
            )
            .map_err(launch_policy::PolicyError::into_acp_error)?;
        }
        let no_replay = policy.no_replay;
        if session_exists {
            tracing::info!(
                session_id = %session_id.0,
                "Reconnect detected: flushing persistence buffer before replay"
            );
            if !no_replay
                && target_client_id.is_none()
                && let Some(handle) = self.resident_handle(&session_id)
            {
                handle
                    .gateway_enabled
                    .store(false, std::sync::atomic::Ordering::Relaxed);
            }
            let mut flush_timer = crate::instrumentation_timer!("session.reconnect_flush");
            flush_timer.with_field("session_id", session_id.0.as_ref());
            if let Err(reason) = self.flush_session(&session_id).await {
                tracing::warn!(
                    session_id = %session_id.0,
                    reason,
                    "Reconnect flush failed"
                );
            }
            drop(flush_timer);
        }
        let initial_reasoning_effort = parse_reasoning_effort_meta(request_meta.as_ref());
        let origin_client = self.origin_client_info_from_meta(request_meta.as_ref());
        let mut load_session_sampling = self.resolve_sampling_config_for_model(
            &self.models_manager.current_model_id(),
            origin_client.clone(),
        );
        self.models_manager.apply_supported_effort(
            &mut load_session_sampling,
            initial_reasoning_effort,
            &session_id,
            EffortTarget::SummaryClient,
        );
        let (summary_client, summary_model) = self.build_summary_client(&load_session_sampling)?;
        let relay_sync = self.start_relay_sync(&session_id, &session_info);
        let mut persistence_timer = crate::instrumentation_timer!("session.load");
        persistence_timer.with_field("session_id", session_id.0.as_ref());
        persistence_timer.with_subphase(fuigo_telemetry::startup::Subphase::SessionLoad);
        let backend = if !pinned_local && self.build_registry_config().is_some() {
            Some(crate::remote::BackendClient::new().with_auth_manager(self.auth_manager.clone()))
        } else {
            None
        };
        let registry_title_sync = self.registry_title_sync();
        // Read the policy before the call: a `cfg.borrow()` inside the argument list would be
        // held across the `.await` below.
        let title_policy = self
            .cfg
            .borrow()
            .session
            .title_policy
            .unwrap_or_default()
            .for_attachment(
                startup_hints_from_meta(request_meta.as_ref(), init.meta.as_ref()).non_interactive,
            );
        // F5 (design §5.5, §6.2, §5.7): a cold load claims the session's writer, with the eager OS attach, before it
        // reads anything; its storage reads and repairs run as that writer (`Access::Owner`), its interrupted-turn
        // recovery writes through it, and the actor it spawns takes it over. A previous writer of the id still in this
        // process: wait up to 10 s, then `still closing`. A resident load reads as an unowned reader.
        let mut load_writer = if session_exists {
            None
        } else {
            Some(
                crate::session::session_writer_lock::claim_writer(
                    &session_id.0,
                    crate::session::persistence::session_dir(&session_info),
                )
                .await?,
            )
        };
        let load_access = match &load_writer {
            Some(writer) => crate::session::storage::Access::Owner(writer),
            None => crate::session::storage::Access::Reader,
        };
        let (persistence_info, persistence) = crate::session::persistence::load_light(
            &session_info,
            backend.as_ref(),
            crate::session::persistence::SessionDeps {
                sampling_client: summary_client,
                storage_mode: self.storage_mode.get(),
                auth_manager: Some(self.auth_manager.clone()),
                relay_sync,
                gateway: Some(self.gateway.clone()),
                session_summary_model: summary_model,
                title_policy,
                registry_title_sync,
                search_index: self.search_index_cell(),
                session_kind: None,
            },
            load_access,
        )
        .await
        .map_err(|e| crate::session::persistence::io_error_to_acp(&e))?;
        drop(persistence_timer);
        let crate::session::persistence::PersistedInfo {
            mut summary,
            chat_history,
            plan_state: _,
            plan_mode_state: persisted_plan_mode,
            updates_file_path,
            rewind_points_file_path,
            signals: persisted_signals,
            announcement_state: persisted_announcement_state,
            goal_mode_state: _persisted_goal_mode,
            workflow_runs: persisted_workflow_runs,
            history_repair_notice,
        } = persistence_info;
        // 1.0.36 item a: a cold load is governed by the client's claim; a session bound in this process or carrying the
        // stored marker must name the same key and hash.
        let cold_policy = if session_exists {
            None
        } else {
            launch_policy::resolve_session_claim(
                &policy_claim,
                Some(session_id.0.as_ref()),
                summary.permission_policy.as_ref(),
            )
            .map_err(launch_policy::PolicyError::into_acp_error)?
        };
        if let Some(policy) = &cold_policy
            && summary.permission_policy.is_none()
        {
            crate::session::persistence::write_permission_policy_marker(&session_info, policy.binding())
                .await
                .map_err(|e| crate::session::persistence::io_error_to_acp(&e))?;
        }
        let persisted_base_url = self
            .resolve_sampling_config_for_model(&summary.current_model_id, origin_client.clone())
            .base_url;
        spawn_sampler_transport_prewarm(&persisted_base_url);
        let restored =
            RestoredSignals::read(persisted_signals.as_ref(), persisted_plan_mode.as_ref());
        let persisted_plan_state = persisted_plan_mode.as_ref().map(|s| s.state);
        self.set_turn_number(&session_id, summary.next_trace_turn);
        tracing::info!(
            session_id = %session_id.0,
            next_trace_turn = summary.next_trace_turn,
            "Loaded session telemetry turn counter from persistence"
        );
        let cursor = request_meta
            .as_ref()
            .and_then(|m| m.get("cursor"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        // The owner's cold load restores the session's stored mode over the request's, when the client
        // asks for it (it shows the notice; it sends no restore with a command-line mode flag or for chat).
        let wants_mode_restore = !foreign_attach
            && request_meta
                .as_ref()
                .and_then(|m| m.get(RESTORE_PERMISSION_MODE_META))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        let reconnect_mode = !foreign_attach
            && !wants_mode_restore
            && request_meta
                .as_ref()
                .and_then(|m| m.get(crate::leader::protocol::RECONNECT_PERMISSION_MODE_KEY))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        // A reconnect also carries the CLI flag for older leaders. It is not a new command-line choice.
        if reconnect_mode && let Some(meta) = request_meta.as_mut() {
            meta.remove(PERMISSION_MODE_FROM_CLI_META);
        }
        let stored_mode =
            crate::session::persistence::restorable_permission_mode(summary.permission_mode.as_deref());
        let restored_mode = if wants_mode_restore && load_writer.is_some() { stored_mode } else { None };
        // A resident load keeps the session's own mode only when it has one stored; otherwise the
        // window's mode raises it, as a cold load would.
        let keeps_stored_mode = wants_mode_restore && stored_mode.is_some();
        // A foreign cold load (another connection's load of this session was in flight and it failed) is not the
        // session's driver: its `_meta` cannot raise the mode, so the configured defaults apply.
        let session_yolo_mode = if foreign_attach {
            self.default_yolo_mode
        } else if let Some(mode) = restored_mode {
            mode == "always-approve"
        } else {
            request_meta
                .as_ref()
                .and_then(|m| m.get("yoloMode"))
                .and_then(|v| v.as_bool())
                .unwrap_or(self.default_yolo_mode)
        };
        let session_auto_mode = if foreign_attach {
            self.default_auto_mode && !session_yolo_mode
        } else if let Some(mode) = restored_mode {
            mode == "auto"
        } else {
            resolve_session_auto_mode(request_meta.as_ref(), self.default_auto_mode, session_yolo_mode)
        };
        #[allow(unused_variables)]
        let session_computer_sessions = resolve_session_computer_sessions(request_meta.as_ref())?;
        let code_restore_info = self
            .restore_session_code(&session_id, &cwd, &summary, policy.restore_code)
            .await;
        let load_envrc = {
            let skip_envrc = request_meta
                .as_ref()
                .and_then(|m| m.get("fuigo/skip_envrc"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if skip_envrc {
                false
            } else {
                self.cfg.borrow().session.load_envrc.unwrap_or(true)
            }
        };
        let envrc = if !load_envrc {
            Some(fuigo_workspace::envrc::envrc_load_disabled())
        } else if session_exists {
            None
        } else {
            Some(fuigo_workspace::envrc::spawn_envrc_load(
                cwd.as_path().to_path_buf(),
            ))
        };
        let recovery = if self.is_resident(&session_id) {
            None
        } else {
            self.record_interrupted_turn(
                &session_id,
                &summary,
                load_writer.as_ref(),
                updates_file_path.as_deref(),
                &persistence,
            )
            .await
        };
        let (recovered_turn, deferred_recovery) = match recovery {
            Some(crate::session::interrupted_turn::RecoveryOutcome::Recorded(recovered)) => {
                (Some(recovered), None)
            }
            Some(crate::session::interrupted_turn::RecoveryOutcome::Deferred(deferred)) => {
                (None, Some(deferred))
            }
            None => (None, None),
        };
        // Test-only: order the replay after the held marker's write (compiled out of every non-test build).
        #[cfg(test)]
        crate::session::persistence::test_seam::await_held_write(&session_id.0).await;
        let (initial_total_tokens, unfinished_subagents, replayed_through) = self
            .replay_transcript_gate(
                &session_id,
                &cwd,
                &updates_file_path,
                ReplayRouting {
                    persist_data: persist_data.as_ref(),
                    target_client_id: target_client_id.as_ref(),
                    cursor: cursor.as_deref(),
                    pager: request_meta
                        .as_ref()
                        .and_then(|meta| meta.get(crate::leader::protocol::PAGER_REPLAY_META)),
                    has_history: summary.num_messages != 0,
                },
                no_replay,
            )
            .await;
        // A replaying load already carried the marker (it was appended before the replay); resume replays nothing,
        // so the attaching client gets it live, else it would never learn the turn was lost.
        // Queued, not awaited: a client may handle notifications only once its load request has returned (the
        // headless `-p` client does), so awaiting its handling here deadlocked the load (P143). The marker is still
        // queued before the load returns, ahead of anything the session sends next; only the delivery log waits.
        if no_replay
            && let Some(recovered) = &recovered_turn
            && let Some(completion) = self.send_interrupted_turn_marker(
                &session_id,
                &recovered.marker_line,
                persist_data.as_ref(),
                target_client_id.as_ref(),
            )
        {
            tokio::spawn(Self::report_interrupted_turn_marker_delivery(
                session_id.clone(),
                completion,
            ));
        }
        let interrupted_turn = recovered_turn.map(|recovered| recovered.turn);
        self.attach_status_line(&session_id, request_meta.as_ref(), init);
        self.attach_user_message_echo(&session_id, request_meta.as_ref(), init);
        let ClientCaps {
            code_nav: client_code_nav_enabled,
            terminal: client_terminal,
            fs_read: client_fs_read,
            fs_write: client_fs_write,
        } = self.resolve_client_caps(request_meta.as_ref(), init);
        let prompt_display_cwd = request_meta
            .as_ref()
            .and_then(|m| m.get("fuigo/display_cwd"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| summary.prompt_display_cwd.clone());
        // What this load's replay showed to every subscriber, for the late-marker delivery of a deferred recovery.
        let broadcast_replay = crate::session::interrupted_turn::BroadcastReplay::new(
            updates_file_path.clone(),
            replayed_through,
            target_client_id.as_ref(),
        );
        let mut saved_pick = None;
        let restored_from_disk = if !self.is_resident(&session_id) {
            tracing::info!(
                session_id = %session_id.0,
                "load_session: spawning new session actor (session not in memory)"
            );
            // Design F5 §6.2: resident at the start (so no claim was taken) but gone at this re-check: its writer is
            // still letting go, and this load never writes without one.
            let Some(session_writer) = load_writer.take() else {
                return Err(crate::session::session_writer_lock::still_closing_error());
            };
            let mut spawn_timer = crate::instrumentation_timer!("session.spawn");
            spawn_timer.with_field("session_id", session_id.0.as_ref());
            spawn_timer.with_subphase(fuigo_telemetry::startup::Subphase::SessionSpawn);
            let model_agent_type = self
                .resolve_model_id(&summary.current_model_id)
                .ok()
                .map(|m| m.info().agent_type.clone());
            if self.models_manager.current_model_id() != summary.current_model_id
                && self.saved_model_is_pending(&summary)
            {
                saved_pick = Some(self.register_saved_pick(&session_id, &summary));
            }
            if summary.model_pinned && saved_pick.is_none() {
                self.require_session_model(&session_id, &summary.current_model_id);
            } else {
                self.set_stands_in(&session_id, saved_pick.is_some());
            }
            let profile_model = self.spawn_and_register_session(
                init,
                SessionSpawnOptions {
                    session_info,
                    cwd: cwd.clone(),
                    mcp_servers,
                    initial_client_mcp_servers,
                    mcp_meta_config_map,
                    plugins,
                    persistence,
                    chat_history,
                    rewind_points_file_path,
                    initial_total_tokens,
                    origin_client: origin_client.clone(),
                    client_code_nav_enabled,
                    client_terminal,
                    client_fs_read,
                    client_fs_write,
                    envrc,
                    persisted_signals,
                    persisted_plan_mode,
                    persisted_goal_mode: _persisted_goal_mode,
                    persisted_workflow_runs,
                    persisted_announcement_state,
                    session_meta: request_meta.as_ref(),
                    model_agent_type: model_agent_type.as_deref(),
                    model_agent_type_inferred: false,
                    // A saved model no list names yet is not the one this actor would sample.
                    session_model_id: if saved_pick.is_some() {
                        self.models_manager.current_model_id()
                    } else {
                        summary.current_model_id.clone()
                    },
                    initial_reasoning_effort: None,
                    session_yolo_mode,
                    session_auto_mode: session_auto_mode && !session_yolo_mode,
                    prompt_display_cwd,
                    is_headless: summary.is_headless(),
                    is_chat_kind: false,
                    launch_policy: cold_policy,
                    session_writer,
                },
            )
            .await
            .inspect_err(|_| self.close_model_pick(&session_id))?;
            // Restore effort and window against the profile's model unless the session has its own pick.
            if let Some(model) = profile_model && !summary.model_pinned && saved_pick.is_none() {
                summary.current_model_id = model;
            }
            self.ensure_catalog_drop_watcher();
            self.prewarm_final_model_base_url(
                &session_id,
                &persisted_base_url,
                origin_client.clone(),
            );
            drop(spawn_timer);
            if let Some(turn) = interrupted_turn {
                self.finish_interrupted_turn(&session_id, turn).await;
            }
            // Only once the actor is registered: a late marker is then delivered live, and the actor has taken its
            // own shared lock before the deferred recovery's shared hold is released.
            if let Some(deferred) = deferred_recovery {
                // The model is told now, before the load returns and so before any prompt can reach the actor: the
                // turn is lost whether or not its late marker lands, and waiting for the marker let the first
                // continuation request go out without the reminder.
                self.note_interrupted_turn(&session_id, deferred.turn());
                self.finish_deferred_recovery(session_id.clone(), deferred, broadcast_replay);
            }
            true
        } else {
            tracing::info!(
                session_id = %session_id.0,
                mcp_server_count = mcp_servers.len(),
                "load_session: reconnecting to existing session, updating MCP servers"
            );
            // Became resident while this load ran: the installed launch policy must match this request's too.
            if !session_exists {
                launch_policy::check_resident_claim(
                    &policy_claim,
                    launch_policy::session_binding(session_id.0.as_ref()).as_ref(),
                )
                .map_err(launch_policy::PolicyError::into_acp_error)?;
            }
            // Became resident while recovery ran (a concurrent load of the same session registered first).
            if let Some(deferred) = deferred_recovery {
                // The model is told now, before the load returns and so before any prompt can reach the actor: the
                // turn is lost whether or not its late marker lands, and waiting for the marker let the first
                // continuation request go out without the reminder.
                self.note_interrupted_turn(&session_id, deferred.turn());
                self.finish_deferred_recovery(session_id.clone(), deferred, broadcast_replay);
            }
            let attach_hints = explicit_startup_hints(request_meta.as_ref());
            self.apply_resident_attach_mcp(
                &session_id,
                foreign_attach,
                initial_client_mcp_servers,
                mcp_servers,
                attach_hints,
            );
            false
        };
        if let Some(notice) = history_repair_notice
            && let Some(handle) = self.resident_handle(&session_id)
        {
            let _ = handle
                .cmd_tx
                .send(SessionCommand::NotifyHistoryRepaired { notice });
        }
        self.announce_config_notices(&session_id, notice_scope).await;
        let snapshot_mode = self
            .emit_background_tasks_snapshot_and_wait(
                &session_id,
                reconnect_mode && !restored_from_disk,
            )
            .await;
        #[allow(unused_variables)]
        let local_transcript_rendered = !no_replay
            && updates_file_path
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok())
                .is_some_and(|m| m.len() > 0);
        self.refresh_reconnect_session_state(
            &session_id,
            client_code_nav_enabled,
            session_yolo_mode,
            session_auto_mode,
            foreign_attach || keeps_stored_mode || reconnect_mode,
        );
        let mut reconnect_ask = false;
        if reconnect_mode {
            let unconfirmed = || {
                crate::acp_error::session_unavailable(
                    "Could not confirm the session's approval mode",
                )
            };
            let handle = self.resident_handle(&session_id).ok_or_else(unconfirmed)?;
            let wanted = if session_yolo_mode {
                "always-approve"
            } else if session_auto_mode {
                "auto"
            } else {
                "ask"
            };
            // A new actor already applied the requested mode with its policy limits at spawn.
            let mode = if restored_from_disk {
                crate::session::persistence::effective_permission_mode(&handle.permission_handle)
            } else if snapshot_mode == Some(wanted) {
                wanted
            } else {
                handle
                    .cmd_tx
                    .send(SessionCommand::StorePermissionMode {
                        yolo: false,
                        auto: false,
                    })
                    .map_err(|_| unconfirmed())?;
                if permission_mode_barrier(&handle, MODE_ACK_BUDGET).await != Some("ask") {
                    return Err(unconfirmed());
                }
                "ask"
            };
            reconnect_ask = mode == "ask" && mode != wanted;
            self.with_resident_mut(&session_id, |h| h.yolo_mode = mode == "always-approve");
        }
        // A resident actor a foreign load started runs its default, not the stored mode; the owner's
        // load applies the stored one (the actor ignores this when the owner started it).
        if keeps_stored_mode && let Some(handle) = self.resident_handle(&session_id) {
            let _ = handle.cmd_tx.send(SessionCommand::ApplyStoredPermissionMode);
        }
        // The owner's flagged load applies the flag's mode to a running session too (lowering
        // included), through the one setter, which stores it; the live mode, the stored mode and the tab then agree.
        if !foreign_attach
            && !reconnect_mode
            && request_meta
                .as_ref()
                .and_then(|m| m.get(PERMISSION_MODE_FROM_CLI_META))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            && let Some(handle) = self.resident_handle(&session_id)
        {
            let _ = handle.cmd_tx.send(SessionCommand::StorePermissionMode {
                yolo: session_yolo_mode,
                auto: session_auto_mode && !session_yolo_mode,
            });
            self.with_resident_mut(&session_id, |h| h.yolo_mode = session_yolo_mode);
        }
        self.maybe_spawn_interactive_trust_prompt(
            &session_id,
            cwd.as_path(),
            remote_settings.as_ref(),
        );
        self.heal_orphaned_subagents(&session_id, &unfinished_subagents)
            .await;
        if saved_pick.is_none() {
            saved_pick = self
                .restore_persisted_model(&session_id, &summary, initial_reasoning_effort)
                .await;
        }
        // A restore that waits for its list has not set the saved window or switch origin: the stand-in keeps the cap.
        if saved_pick.is_some()
            && let Some(handle) = self.resident_handle(&session_id)
        {
            handle.context_window_selection.store(
                summary.context_window.map_or(0, std::num::NonZeroU64::get),
                std::sync::atomic::Ordering::Relaxed,
            );
            let _ = handle
                .cmd_tx
                .send(crate::session::SessionCommand::SetSwitchAuto { auto: summary.auto_window });
            // The effort given with the load is the saved model's: saved now, not only once the model lands.
            if let Some(effort) = initial_reasoning_effort {
                let _ = handle.persistence_tx.send(crate::session::persistence::PersistenceMsg::CurrentModel {
                    respond_to: None,
                    model_id: None,
                    agent_name: None,
                    reasoning_effort: Some(Some(effort)),
                    context_window: None,
                });
            }
        }
        // After the persisted-model restore, not before: a restore that changes the model rewrites the system head to the new
        // model's default prompt, which would silently discard the override the owner just loaded with. Commands reach the
        // actor in order, so enqueued last the override is the head the next model request is built from.
        {
            let init_meta = self
                .initialize_request
                .get()
                .and_then(|init| init.meta.as_ref());
            self.apply_attach_prompt_and_hooks(&session_id, request_meta.as_ref(), init_meta, foreign_attach);
        }
        let (model_state, mut response_meta) = self
            .build_attach_response_meta(&session_id, &summary, persist_data, code_restore_info)
            .await;
        // 1.0.36 item a: the ack, only for a governed session (its binding in this process, else the process policy).
        if let Some(ack) = launch_policy::session_ack(
            launch_policy::session_binding(session_id.0.as_ref())
                .as_ref()
                .map(|b| b.sha256.as_str()),
        ) {
            match response_meta.as_object_mut() {
                Some(obj) => {
                    obj.insert(launch_policy::META_ACK.to_owned(), ack);
                }
                None => response_meta = serde_json::json!({ launch_policy::META_ACK: ack }),
            }
        }
        if let Some(owed) = self.folder_trust_reload_owed_meta(&session_id, session_exists)
            && let Some(obj) = response_meta.as_object_mut()
        {
            obj.insert(super::FOLDER_TRUST_RELOAD_OWED_META.to_owned(), owed);
        }
        if reconnect_ask {
            response_meta[RESTORE_PERMISSION_MODE_META] = "ask".into();
        }
        // The mode the session runs in, for the owner to show; a foreign attach is told nothing.
        // An actor slower than the barrier still gets its mode reported, so the notice is shown late, never hidden: the
        // stored mode when the apply of it is queued (the live state has not taken it yet), else the live state.
        if wants_mode_restore
            && let Some(handle) = self.resident_handle(&session_id)
            && let Some(obj) = response_meta.as_object_mut()
        {
            let mode = match (
                permission_mode_barrier(&handle, MODE_ACK_BUDGET).await,
                stored_mode,
            ) {
                (Some(mode), _) => mode,
                (None, Some(stored)) if keeps_stored_mode => stored,
                (None, _) => crate::session::persistence::effective_permission_mode(&handle.permission_handle),
            };
            obj.insert(RESTORE_PERMISSION_MODE_META.to_owned(), mode.into());
            // The handle's mirror (subagents inherit it) follows the mode the session now runs in.
            self.with_resident_mut(&session_id, |h| h.yolo_mode = mode == "always-approve");
        }
        fuigo_telemetry::unified_log::info("session loaded", Some(session_id.0.as_ref()), None);
        let restores_plan_review =
            restored.awaiting_plan_approval && self.resident_handle(&session_id).is_some();
        if restores_plan_review && let Some(obj) = response_meta.as_object_mut() {
            obj.insert(PLAN_REVIEW_RESTORING_META.to_owned(), true.into());
        }
        let config_options = self.acp_config_options(Some(&session_id), &model_state);
        let modes = self.advertised_session_modes(&session_id, persisted_plan_state);
        let response = acp::LoadSessionResponse::new()
            .modes(Some(modes))
            .models(Some(model_state))
            .config_options(Some(config_options))
            .meta(response_meta.as_object().cloned());
        if let Some(handle) = self.resident_handle(&session_id) {
            let _ = handle.cmd_tx.send(SessionCommand::AdvertiseCommands);
            if restores_plan_review {
                let _ = handle.cmd_tx.send(SessionCommand::RestorePlanApproval);
            }
        }
        if self.product_analytics_enabled() {
            log_event(fuigo_telemetry::events::SessionLoad {
                session_id: session_id.0.to_string(),
                compaction_count: restored.compaction_count,
                turn_count: restored.turn_count,
                tool_call_count: restored.tool_call_count,
                plan_mode_state: restored.plan_mode_state,
                permission_mode: if session_yolo_mode {
                    fuigo_telemetry::enums::PermissionMode::AlwaysApprove
                } else if session_auto_mode
                    && crate::util::config::auto_permission_mode_enabled_from_disk()
                {
                    fuigo_telemetry::enums::PermissionMode::Auto
                } else {
                    fuigo_telemetry::enums::PermissionMode::Ask
                },
                model_id: summary.current_model_id.0.to_string(),
                restored_from_disk: true,
            });
        }
        log_session_started(
            &session_id,
            op.start_kind(),
            attach_started_at.elapsed(),
            restored_from_disk,
        );
        self.display_clients
            .borrow_mut()
            .attached(display_connection, &session_id.0);
        if let Some(pick) = saved_pick {
            let saved = StartPick::Saved(Box::new(summary), initial_reasoning_effort);
            self.run_start_pick(session_id, pick, saved);
        }
        Ok(response)
    }
    /// Records a turn the previous process never finished (see `recover_interrupted_turn` for the liveness,
    /// idempotency and ordering rules); the caller finishes it once the actor is up.
    async fn record_interrupted_turn(
        &self,
        session_id: &acp::SessionId,
        summary: &crate::session::persistence::Summary,
        session_writer: Option<&fuigo_session_writer::SessionWriter>,
        updates_file_path: Option<&std::path::Path>,
        persistence: &crate::session::persistence::PersistenceHandle,
    ) -> Option<crate::session::interrupted_turn::RecoveryOutcome> {
        // Only a cold load recovers, and it holds the session's writer (design F5 §5.5). A load that found the session
        // resident has none: the live actor owns the session, so there is nothing to recover.
        let session_writer = session_writer?;
        // Owned, so an append that outlives the recovery's bound can be finished after this load returns.
        let persistence = persistence.clone();
        let outcome = crate::session::interrupted_turn::recover_interrupted_turn(
            session_writer,
            updates_file_path,
            summary,
            session_id,
            move |update| async move { persistence.append_update_durably(update).await },
        )
        .await?;
        if let crate::session::interrupted_turn::RecoveryOutcome::Recorded(recovered) = &outcome {
            Self::log_recorded_interrupted_turn(session_id, &recovered.turn);
        }
        Some(outcome)
    }
    fn log_recorded_interrupted_turn(
        session_id: &acp::SessionId,
        turn: &crate::session::interrupted_turn::InterruptedTurn,
    ) {
        tracing::warn!(
            session_id = %session_id.0,
            trace_turn = ?turn.trace_turn,
            prompt_id = %turn.prompt_id,
            started_at = ?turn.started_at,
            "load_session: previous process left a turn unfinished; recorded it as interrupted"
        );
        fuigo_telemetry::unified_log::warn(
            "load_session: interrupted turn recorded",
            Some(session_id.0.as_ref()),
            Some(serde_json::json!({
                "trace_turn": turn.trace_turn,
                "prompt_id": turn.prompt_id,
                "started_at": turn.started_at,
            })),
        );
    }
    /// Finishes a recovery whose marker append outlived its bound: when the append commits, the lost turn is closed
    /// and, if the session is still loaded, the client gets the marker live (unless the load's own replay, which
    /// read `updates.jsonl` through `replayed`'s offset, already carried it) and the trace gets its turn result. The
    /// model's reminder is not left to this task: the load queues it before returning (`note_interrupted_turn`). The
    /// task is bound to the agent (`spawn_bound`): it holds a `LocalRef`, and an agent dropped first drops it (the
    /// handle then completes).
    pub(super) fn finish_deferred_recovery(
        &self,
        session_id: acp::SessionId,
        deferred: crate::session::interrupted_turn::DeferredRecovery,
        replayed: Option<crate::session::interrupted_turn::BroadcastReplay>,
    ) -> tokio::task::JoinHandle<()> {
        self.spawn_bound(move |agent_ref| Box::pin(async move {
            #[cfg(test)]
            let _done = crate::session::persistence::test_seam::FinisherDone(session_id.0.to_string());
            let Some(recovered) = deferred.finish().await else {
                return;
            };
            Self::log_recorded_interrupted_turn(&session_id, &recovered.turn);
            let agent = agent_ref.get();
            if agent.resident_handle(&session_id).is_none() {
                // Unloaded meanwhile: the marker is on disk, and the next load replays it.
                return;
            }
            // The model was told when the load spawned the actor (`note_interrupted_turn`); only the trace result is
            // left, and it does not wait on the client.
            agent.upload_interrupted_turn_result(&session_id, &recovered.turn).await;
            // The load's replay ran just after recovery returned `Deferred`: a marker it already carried to every
            // subscriber is not forwarded again (see `forward_late_marker_unless_replayed`).
            crate::session::interrupted_turn::forward_late_marker_unless_replayed(
                replayed,
                &recovered.marker_line,
                || {
                    agent.forward_interrupted_turn_marker(
                        &session_id,
                        &recovered.marker_line,
                        None,
                        None,
                    )
                },
            )
            .await;
        }))
    }
    /// Sends the interrupted-turn marker to the attaching client as a live (not replayed) update and waits for the
    /// client to handle it. Only for callers that are not inside the client's own `session/load` (see `load_session`).
    async fn forward_interrupted_turn_marker(
        &self,
        session_id: &acp::SessionId,
        marker_line: &str,
        persist_data: Option<&serde_json::Value>,
        target_client_id: Option<&serde_json::Value>,
    ) {
        if let Some(completion) =
            self.send_interrupted_turn_marker(session_id, marker_line, persist_data, target_client_id)
        {
            Self::report_interrupted_turn_marker_delivery(session_id.clone(), completion).await;
        }
    }
    /// Queues the interrupted-turn marker for the attaching client as a live (not replayed) update; the receiver
    /// resolves once the client has handled it.
    fn send_interrupted_turn_marker(
        &self,
        session_id: &acp::SessionId,
        marker_line: &str,
        persist_data: Option<&serde_json::Value>,
        target_client_id: Option<&serde_json::Value>,
    ) -> Option<tokio::sync::oneshot::Receiver<fuigo_acp_lib::AcpResult<()>>> {
        let mut collapser = crate::session::storage::ReplayToolCollapser::new();
        let completion = self.forward_raw_replay_line(
            marker_line,
            persist_data,
            target_client_id,
            None,
            false,
            &mut collapser,
        );
        if completion.is_none() {
            tracing::warn!(
                session_id = %session_id.0,
                "load_session: interrupted-turn marker could not be forwarded"
            );
        }
        completion
    }
    /// Logs a marker the client did not handle.
    async fn report_interrupted_turn_marker_delivery(
        session_id: acp::SessionId,
        completion: tokio::sync::oneshot::Receiver<fuigo_acp_lib::AcpResult<()>>,
    ) {
        if let Ok(Err(error)) = completion.await {
            tracing::warn!(
                session_id = %session_id.0,
                ?error,
                "load_session: interrupted-turn marker was not delivered"
            );
        }
    }
    /// Uploads the `turn_result.json` the dead process never wrote, so the trace turn is not left with start-of-turn artifacts only.
    async fn finish_interrupted_turn(
        &self,
        session_id: &acp::SessionId,
        turn: crate::session::interrupted_turn::InterruptedTurn,
    ) {
        self.note_interrupted_turn(session_id, &turn);
        self.upload_interrupted_turn_result(session_id, &turn).await;
    }
    /// Queues the model's interrupted-turn reminder on the resident actor, ahead of any prompt sent after this.
    fn note_interrupted_turn(
        &self,
        session_id: &acp::SessionId,
        turn: &crate::session::interrupted_turn::InterruptedTurn,
    ) {
        if let Some(handle) = self.resident_handle(session_id) {
            let _ = handle
                .cmd_tx
                .send(crate::session::SessionCommand::NoteInterruptedTurn { turn: turn.clone() });
        }
    }
    /// Uploads the lost turn's `turn_result.json` (see [`Self::finish_interrupted_turn`]).
    async fn upload_interrupted_turn_result(
        &self,
        session_id: &acp::SessionId,
        turn: &crate::session::interrupted_turn::InterruptedTurn,
    ) {
        let Some(handle) = self.resident_handle(session_id) else {
            return;
        };
        // No trace turn when the lost turn is not the summary's newest prompt: nothing names its trace dir.
        if let Some(trace_turn) = turn.trace_turn
            && let Some(ctx) = self.get_trace_context(&handle.info, trace_turn).await
        {
            let result = turn.turn_result();
            crate::upload::turn::spawn_upload_task("interrupted_turn_result", async move {
                crate::upload::trace::upload_turn_result(
                    &ctx,
                    &result,
                    crate::upload::turn::UploadWait::Confirm,
                )
                .await;
            });
        }
    }
    /// Refuses a cwd that is neither a fuigo worktree nor the session's own, so it cannot detach a real checkout.
    async fn restore_session_code(
        &self,
        session_id: &acp::SessionId,
        cwd: &AbsPathBuf,
        summary: &crate::session::persistence::Summary,
        restore_code_requested: bool,
    ) -> Option<serde_json::Value> {
        let registry_client_for_restore = self.session_registry_client();
        if restore_code_requested && registry_client_for_restore.is_none() {
            fuigo_workspace::session::git::warn_registry_disabled_restore(session_id.0.as_ref());
        }
        let restore_checkout_allowed = fuigo_workspace::session::git::restore_code_checkout_allowed(
            cwd.as_path(),
            Some(summary.info.cwd.as_str()),
        );
        if restore_code_requested
            && !restore_checkout_allowed
            && let Some(ref target_sha) = summary.head_commit
        {
            tracing::warn!(
                target: fuigo_workspace::session::git::RESTORE_CODE_LOG,
                session_id = %session_id.0,
                supplied_cwd = %cwd.as_str(),
                persisted_cwd = %summary.info.cwd,
                target_sha = %target_sha,
                "restore_code: skipping session HEAD checkout — supplied cwd is neither a fuigo worktree nor the session's persisted cwd (refusing to detach the source repo)"
            );
            fuigo_telemetry::unified_log::warn(
                "restore_code: skipped session HEAD checkout (unsafe cwd)",
                Some(session_id.0.as_ref()),
                Some(serde_json::json!({
                    "supplied_cwd": cwd.as_str(),
                    "persisted_cwd": summary.info.cwd,
                    "target_sha": target_sha,
                })),
            );
        }
        let mut code_restore_info: Option<serde_json::Value> = None;
        if restore_code_requested
            && restore_checkout_allowed
            && let Some(ref target_sha) = summary.head_commit
        {
            use fuigo_workspace::session::git::RestoreKind;
            let outcome = fuigo_workspace::session::git::checkout_session_commit(
                cwd.as_path(),
                target_sha,
                true,
                session_id.0.as_ref(),
            )
            .await;
            let kind = if !outcome.checked_out {
                RestoreKind::CheckoutFailed
            } else {
                match registry_client_for_restore {
                    None => RestoreKind::RegistryOff,
                    Some(registry_client) => {
                        let _ = registry_client;
                        RestoreKind::RegistryOff
                    }
                }
            };
            code_restore_info =
                crate::agent::restore_code::build_code_restore_meta(target_sha, &outcome, kind);
        }
        code_restore_info
    }
    /// Replay-gate phase: replay the transcript (unless `no_replay`), reopen the live-output gate, drain deltas so replay precedes the response.
    /// Stale-task reconciliation runs even under `no_replay`: it corrects state (queued, but awaited only after a replay).
    pub(super) async fn replay_transcript_gate(
        &self,
        session_id: &acp::SessionId,
        cwd: &AbsPathBuf,
        updates_file_path: &Option<PathBuf>,
        routing: ReplayRouting<'_>,
        no_replay: bool,
    ) -> (u64, Vec<(String, String)>, Option<u64>) {
        let session_id = session_id.clone();
        let cwd = cwd.clone();
        let updates_file_path = updates_file_path.clone();
        let persist_data = routing.persist_data.cloned();
        let target_client_id = routing.target_client_id.cloned();
        let cursor = routing.cursor.map(str::to_string);
        let replay_id = routing.pager.filter(|value| value.is_string());
        let mut incomplete = false;
        let mut record_read_error = |error: std::io::Error, expected: bool| {
            if expected || error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(session_id = %session_id.0, %error, "Could not read the full session history");
                incomplete = true;
            }
        };
        let (initial_total_tokens, delta_completions, unfinished_subagents, replayed_through) = if no_replay {
            tracing::info!(
                session_id = %session_id.0,
                "Skipping session replay (session/resume, or a noReplay load)"
            );
            (
                Self::extract_initial_tokens_from_updates(&updates_file_path),
                Vec::new(),
                Vec::new(),
                None,
            )
        } else {
            let mut collapser = ReplayToolCollapser::new();
            let (tokens, replay_end_offset, unfinished_subagents) = match self
                .replay_session_updates(
                    &session_id,
                    &cwd,
                    &updates_file_path,
                    persist_data.as_ref(),
                    target_client_id.as_ref(),
                    replay_id,
                    cursor.as_deref(),
                    &mut collapser,
                )
                .await
            {
                Ok(replay) => replay,
                Err(error) => {
                    record_read_error(error, routing.has_history);
                    (0, 0, Vec::new())
                }
            };
            let cursor_mark_replay = cursor.is_none();
            let _timer = crate::instrumentation_timer!("session.delta_flush_replay");
            let (completions, replayed_through) = match self.flush_session(&session_id).await {
                Ok(()) => self.replay_session_updates_from_offset_enqueue(
                    &session_id,
                    &updates_file_path,
                    replay_end_offset,
                    persist_data.as_ref(),
                    target_client_id.as_ref(),
                    replay_id,
                    cursor_mark_replay,
                    &mut collapser,
                )
                .unwrap_or_else(|error| {
                    record_read_error(error, routing.has_history || replay_end_offset != 0);
                    (Vec::new(), replay_end_offset)
                }),
                Err(reason) => {
                    tracing::warn!(
                        session_id = %session_id.0,
                        reason,
                        "Post-replay flush failed, skipping delta replay"
                    );
                    (Vec::new(), replay_end_offset)
                }
            };
            (
                tokens,
                completions,
                unfinished_subagents,
                Some(replayed_through),
            )
        };
        if target_client_id.is_none()
            && let Some(handle) = self.resident_handle(&session_id)
        {
            handle
                .gateway_enabled
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        for rx in delta_completions {
            let _ = rx.await;
        }
        let reconcile_completions = {
            let _timer = crate::instrumentation_timer!("session.reconcile_stale_tasks");
            self.reconcile_stale_background_tasks(&session_id, &updates_file_path)
        };
        if no_replay {
            // Nothing was replayed for these to follow, and a no-replay client may handle notifications only once its
            // load request has returned (headless `-p`): awaiting them here would deadlock the load (P143). They are
            // queued before the load returns either way.
            if !reconcile_completions.is_empty() {
                tokio::spawn(async move {
                    for rx in reconcile_completions {
                        let _ = rx.await;
                    }
                });
            }
        } else {
            for rx in reconcile_completions {
                let _ = rx.await;
            }
        }
        if incomplete
            && routing
                .pager
                .is_some_and(|value| value.as_bool() == Some(true) || value.is_string())
        {
            let mut meta = None;
            if let Some(id) = replay_id {
                super::stamp_meta_value(
                    &mut meta,
                    crate::leader::protocol::PAGER_REPLAY_META,
                    id,
                );
            }
            if let Some(target) = target_client_id.as_ref() {
                super::stamp_meta_value(&mut meta, "fuigo/leaderClientId", target);
            }
            let notice = crate::extensions::notification::SessionNotification {
                session_id,
                update: crate::extensions::notification::SessionUpdate::ConfigNotice {
                    message: "Could not read the full session history.".into(),
                },
                meta: meta.map(serde_json::Value::Object),
            };
            if let Ok(params) = serde_json::value::to_raw_value(&notice) {
                let _ = self
                    .gateway
                    .forward_with_completion(acp::ExtNotification::new(
                        "fuigo/session/update",
                        params.into(),
                    ))
                    .await;
            }
        }
        (initial_total_tokens, unfinished_subagents, replayed_through)
    }
    /// Enqueue a persist+broadcast of the live task list before `session/load`
    /// returns. Cold spawn has an empty registry, so this writes `tasks: []` and
    /// supersedes a stale persisted Running snapshot.
    async fn emit_background_tasks_snapshot_and_wait(
        &self,
        session_id: &acp::SessionId,
        check_mode: bool,
    ) -> Option<&'static str> {
        let Some(handle) = self.resident_handle(session_id) else {
            tracing::warn!(
                session_id = %session_id.0,
                "skipping background_tasks snapshot: session is not resident"
            );
            return None;
        };
        let (respond_to, rx) = tokio::sync::oneshot::channel();
        if handle
            .cmd_tx
            .send(crate::session::SessionCommand::EmitBackgroundTasksSnapshot {
                respond_to: Some(respond_to),
                pending: None,
            })
            .is_err()
        {
            tracing::warn!(
                session_id = %session_id.0,
                "skipping background_tasks snapshot: session command channel closed"
            );
            return None;
        }
        let ack = tokio::time::timeout(BACKGROUND_TASKS_SNAPSHOT_ACK_BUDGET, rx).await;
        if !matches!(ack, Ok(Ok(()))) {
            tracing::warn!(
                session_id = %session_id.0,
                "background_tasks snapshot was not acknowledged within its budget"
            );
        }
        // Both replies follow queued mode changes. A slow MCP update can delay the snapshot.
        match ack {
            Ok(Ok(())) if check_mode => Some(
                crate::session::persistence::effective_permission_mode(&handle.permission_handle),
            ),
            Err(_) if check_mode => {
                permission_mode_barrier(&handle, std::time::Duration::from_secs(20)).await
            }
            _ => None,
        }
    }
    /// Reconnect phase: re-apply per-client capability and permission state to the resident handle, which still reflects the client that spawned it.
    /// `foreign_attach`: another live connection drives this session, so the request's `_meta` mode (upgrade) is ignored.
    pub(super) fn refresh_reconnect_session_state(
        &self,
        session_id: &acp::SessionId,
        client_code_nav_enabled: bool,
        session_yolo_mode: bool,
        session_auto_mode: bool,
        foreign_attach: bool,
    ) {
        let (session_yolo_mode, session_auto_mode) =
            (session_yolo_mode && !foreign_attach, session_auto_mode && !foreign_attach);
        let session_id = session_id.clone();
        self.with_resident_mut(&session_id, |handle| {
            handle.code_nav_enabled = client_code_nav_enabled;
            if session_yolo_mode && !handle.yolo_mode {
                tracing::debug!(
                    session_id = %session_id.0,
                    "Setting YOLO mode on reconnect from load_session request metadata"
                );
                handle.yolo_mode = true;
                let _ = handle
                    .cmd_tx
                    .send(SessionCommand::SetYoloMode { enabled: true });
            }
            if session_auto_mode
                && !session_yolo_mode
                && crate::util::config::auto_permission_mode_enabled_from_disk()
            {
                tracing::debug!(
                    session_id = %session_id.0,
                    "Setting auto mode on reconnect from load_session request metadata"
                );
                handle.yolo_mode = false;
                let _ = handle
                    .cmd_tx
                    .send(SessionCommand::SetAutoMode { enabled: true });
            }
        });
    }
    /// Heal crash-orphaned subagents from both sources (replayed spawns with no finish, on-disk `running` metas).
    /// The pass is keyed by id so a double orphan heals once.
    /// Runs under `noReplay` too, and persists: skipping corrupts disk.
    async fn heal_orphaned_subagents(
        &self,
        session_id: &acp::SessionId,
        unfinished_subagents: &[(String, String)],
    ) {
        let session_id = session_id.clone();
        let orphan_parent = self
            .resident_handle(&session_id)
            .map(|handle| (handle.cmd_tx.clone(), handle.info.cwd.clone()));
        if let Some((parent_cmd_tx, session_cwd)) = orphan_parent {
            let session_dir = crate::session::persistence::session_dir(&SessionInfo {
                id: session_id.clone(),
                cwd: session_cwd,
            });
            crate::agent::subagent::reconcile_orphaned_subagents_with_backend(
                unfinished_subagents,
                &fuigo_tools::implementations::fuigo_build::task::backend::ChannelBackend::new(
                    self.subagent_event_tx.event_sender().0,
                ),
                &session_dir,
                session_id.0.as_ref(),
                &self.gateway,
                Some(&parent_cmd_tx),
                // The agent holds no writer for the resident parent: its records route to the parent actor.
                None,
                crate::agent::subagent::ORPHAN_RECONCILE_REASON,
                self.session_registry.live_orphan_heal_lock(&session_id),
            )
            .await;
        }
    }
    /// Model-restore phase: point the actor at the persisted model without writing the global `current_model_id` (shared across leader clients).
    /// A vanished model falls back within its family, or blocks prompts.
    pub(super) async fn restore_persisted_model(
        &self,
        session_id: &acp::SessionId,
        summary: &crate::session::persistence::Summary,
        initial_reasoning_effort: Option<ReasoningEffort>,
    ) -> Option<Rc<ModelPick>> {
        let saved = &summary.current_model_id;
        let on_another = self
            .resident_handle(session_id)
            .is_some_and(|handle| handle.model_id != *saved);
        if on_another && self.saved_model_is_pending(summary) {
            return (self.pending_model(session_id).as_ref() != Some(saved))
                .then(|| self.register_saved_pick(session_id, summary));
        }
        let _ = self
            .restore_saved_model(session_id, summary, initial_reasoning_effort, None)
            .await;
        None
    }
    /// No connection: the session asks for its own model, and goes on asking when a client leaves.
    fn register_saved_pick(
        &self,
        session_id: &acp::SessionId,
        summary: &crate::session::persistence::Summary,
    ) -> Rc<ModelPick> {
        if summary.model_pinned {
            self.require_session_model(session_id, &summary.current_model_id);
        }
        self.register_model_pick(
            session_id,
            &summary.current_model_id,
            None,
            summary.model_pinned,
            None,
        )
    }
    /// Whether a saved session's model is not in the catalog while a list that may name it is missing, or while no list
    /// is coming at all (a pinned model then blocks the prompts).
    fn saved_model_is_pending(&self, summary: &crate::session::persistence::Summary) -> bool {
        let saved = &summary.current_model_id;
        // A model at an effort that has its own id is saved as that id and the effort: it is all there.
        let variant = self.models_manager.effort_variant(&saved.0);
        let complete = variant.is_some_and(|(_, effort)| summary.reasoning_effort == Some(effort));
        // Without a credential no list can come, so the fallback is final and saved.
        !complete
            // A model the bundled list hides (e.g. `flux-fast`) would be restored as another entry: a fallback too.
            && !self.resolve_asked_model(saved).is_ok_and(|model| !model.info.hidden)
            && (self.models_manager.model_lists_incomplete(&saved.0)
                || (!summary.model_pinned
                    && !self.models_manager.has_fetched_real_catalog()
                    && self.models_manager.catalog_fetch_has_credential()))
    }
    /// `pick`: the restore comes from the session's pending pick, so the lists had their time.
    pub(super) async fn restore_saved_model(
        &self,
        session_id: &acp::SessionId,
        summary: &crate::session::persistence::Summary,
        initial_reasoning_effort: Option<ReasoningEffort>,
        pick: Option<&ModelPick>,
    ) -> Result<acp::SetSessionModelResponse, acp::Error> {
        let session_id = session_id.clone();
        let persisted_model = summary.current_model_id.clone();
        let models = self.models_manager.models();
        let available = self.models_manager.available();
        if summary.model_pinned {
            self.require_session_model(&session_id, &persisted_model);
            // Saved as an effort's own id, with that effort: its model is all there. Otherwise only once the lists had their time.
            let wanted = match self.models_manager.effort_variant(&persisted_model.0) {
                Some((parent, effort)) if pick.is_some() || summary.reasoning_effort == Some(effort) => parent,
                _ => persisted_model.clone(),
            };
            if let Err(error) = self.usable_model(&wanted) {
                if let Some(handle) = self.resident_handle(&session_id) {
                    handle.context_window_selection.store(
                        summary.context_window.map_or(0, std::num::NonZeroU64::get),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                return Err(error);
            }
        } else {
            self.pinned_model_sessions.borrow_mut().remove(&session_id);
            self.session_registry.take_unavailable_model(&session_id);
        }
        let resolved_catalog_key = resolve_catalog_key(&models, &persisted_model);
        tracing::debug!(
            session_id = %session_id.0,
            persisted = %persisted_model.0,
            resolved_catalog_key = ?resolved_catalog_key.as_ref().map(|k| k.0.as_ref()),
            available_count = available.len(),
            contains_persisted = available.contains_key(&persisted_model),
            available_keys = ?available.keys().take(10).collect::<Vec<_>>(),
            "load_session: restoring persisted model (debug)"
        );
        // An unpinned session moved off its saved model at load had an automatic switch.
        let mut fell_back = false;
        // A list that could not be loaded removed nothing: the saved model stays saved, for the next load.
        // Also a load of a session already on it (no pick): it is not moved off.
        let fallback = if summary.model_pinned {
            Fallback::Keep(persisted_model.clone())
        } else if self.saved_model_is_pending(summary) {
            Fallback::Unverified
        } else {
            crate::agent::models::fallback_for_unavailable(&persisted_model, &models, &available)
        };
        if let Some(pick) = pick {
            pick.announced
                .set(!matches!(fallback, Fallback::Keep(_) | Fallback::Unverified));
        }
        let model_id = match fallback {
            // Only an effort of another model sends this name: the switch needs the name for the effort.
            Fallback::Keep(_) if self.models_manager.effort_variant(&persisted_model.0).is_some() => {
                persisted_model
            }
            Fallback::Keep(catalog_key) => {
                if catalog_key != persisted_model {
                    tracing::info!(
                        session_id = %session_id.0,
                        persisted = %persisted_model.0,
                        catalog_key = %catalog_key.0,
                        "load_session: mapped persisted routing slug to catalog key"
                    );
                    fuigo_telemetry::unified_log::info(
                        "load_session: mapped persisted routing slug to catalog key",
                        Some(session_id.0.as_ref()),
                        Some(serde_json::json!({
                            "persisted_model": persisted_model.0.as_ref(),
                            "catalog_key": catalog_key.0.as_ref(),
                        })),
                    );
                }
                catalog_key
            }
            Fallback::Unverified => {
                tracing::warn!(
                    session_id = %session_id.0,
                    persisted = %persisted_model.0,
                    "load_session: model catalog empty at load; keeping persisted model unverified (catalog fetch may still be in flight)"
                );
                fuigo_telemetry::unified_log::warn(
                    "load_session: model catalog empty, keeping persisted model unverified",
                    Some(session_id.0.as_ref()),
                    Some(serde_json::json!({
                        "persisted_model": persisted_model.0.as_ref(),
                    })),
                );
                persisted_model
            }
            Fallback::SameFamily(fallback) => {
                tracing::warn!(
                    session_id = %session_id.0,
                    previous = %persisted_model.0,
                    new = %fallback.0,
                    "Persisted model no longer available, auto-switching within family"
                );
                let reason = format!(
                    "Model \"{}\" is no longer available for your account.",
                    persisted_model.0,
                );
                self.send_model_auto_switched(&session_id, &persisted_model, &fallback, &reason)
                    .await;
                fell_back = true;
                fallback
            }
            Fallback::Blocked(fallback) => {
                tracing::warn!(
                    session_id = %session_id.0,
                    previous = %persisted_model.0,
                    fallback = %fallback.0,
                    available_count = available.len(),
                    available_keys = ?available.keys().take(10).collect::<Vec<_>>(),
                    "Persisted model no longer available, no same-family fallback — blocking prompts for this session"
                );
                fuigo_telemetry::unified_log::warn(
                    "load_session: persisted model unavailable, no same-family fallback",
                    Some(session_id.0.as_ref()),
                    Some(serde_json::json!({
                        "persisted_model": persisted_model.0.as_ref(),
                        "fallback_model": fallback.0.as_ref(),
                        "available_count": available.len(),
                    })),
                );
                let reason = format!(
                    "Model \"{}\" is no longer available. Please start a new session.",
                    persisted_model.0,
                );
                let empty_id = acp::ModelId::new(String::new());
                self.send_model_auto_switched(&session_id, &persisted_model, &empty_id, &reason)
                    .await;
                self.session_registry
                    .set_unavailable_model(&session_id, persisted_model.clone());
                // The restore onto the fallback row is an automatic switch too, saved for the next resume.
                fell_back = true;
                fallback
            }
        };
        tracing::debug!(
            session_id = %session_id.0,
            final_model_id = %model_id.0,
            "load_session: resolved final model_id for set_session_model"
        );
        let auto_window = summary.auto_window || fell_back;
        {
            let _timer = crate::instrumentation_timer!("session.restore_model");
            let restore_effort = initial_reasoning_effort.or(summary.reasoning_effort);
            // A saved window is applied once the catalog is known; without one the selection is kept and applied at the next turn
            let catalog_ready = summary.context_window.is_none()
                || if pick.is_some() {
                    self.models_manager.has_fetched_real_catalog()
                } else {
                    self.models_manager.wait_for_first_catalog().await
                };
            let restore_window = if catalog_ready {
                crate::agent::handlers::model_switch::SwitchContextWindow::Set(
                    summary.context_window,
                )
            } else {
                if let Some(handle) = self.resident_handle(&session_id) {
                    handle.context_window_selection.store(
                        summary.context_window.map_or(0, std::num::NonZeroU64::get),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                crate::agent::handlers::model_switch::SwitchContextWindow::Preserve
            };
            // Loaded before the switch, so a restore that fails (no catalog yet) still caps the next turn.
            // The same handle `apply` uses, which also waits for a load that is not resident yet.
            if let Some(handle) = self.session_handle_waiting_for_load(&session_id).await {
                let _ = handle
                    .cmd_tx
                    .send(crate::session::SessionCommand::SetSwitchAuto { auto: auto_window });
            }
            match crate::agent::handlers::model_switch::apply_pick(
                self,
                acp::SetSessionModelRequest::new(session_id.to_owned(), model_id),
                crate::agent::handlers::model_switch::SwitchEffort::Set(restore_effort),
                restore_window,
                crate::agent::handlers::model_switch::ConfigNotice::Skip,
                Some(crate::session::ModelSwitchOrigin::Restore {
                    auto: Some(auto_window),
                }),
                pick,
            )
            .await
            {
                // The fallback is saved as automatic, so the next resume keeps the cap.
                Ok(response) => {
                    if fell_back && !summary.auto_window {
                        self.persist_switch_auto(&session_id, true).await;
                    }
                    Ok(response)
                }
                Err(err) => {
                    tracing::warn!(
                        session_id = %session_id.0,
                        error = ?err,
                        "load_session: restoring persisted model/effort failed; session keeps spawn defaults"
                    );
                    // The saved window is not for the model that stands in.
                    if pick.is_some()
                        && let Some(handle) = self.resident_handle(&session_id)
                    {
                        let _ = handle
                            .cmd_tx
                            .send(crate::session::SessionCommand::SetSwitchAuto { auto: true });
                    }
                    Err(err)
                }
            }
        }
    }
    /// Response phase: assemble the attach `_meta`, including the running prompt id a mid-turn loader adopts to pass the `session/update` gate.
    async fn build_attach_response_meta(
        &self,
        session_id: &acp::SessionId,
        summary: &crate::session::persistence::Summary,
        persist_data: Option<serde_json::Value>,
        code_restore_info: Option<serde_json::Value>,
    ) -> (acp::SessionModelState, serde_json::Value) {
        let session_id = session_id.clone();
        let mut response_meta_map = serde_json::Map::new();
        response_meta_map.insert("sessionId".to_string(), serde_json::json!(session_id));
        if let Some(persist) = persist_data {
            response_meta_map.insert("fuigo/persist".to_string(), persist);
        }
        let session_cwd = self
            .resident_handle(&session_id)
            .map(|h| h.info.cwd_path());
        let indexed_roots = session_cwd
            .as_deref()
            .map(|c| self.indexed_roots_for(c))
            .unwrap_or_default();
        response_meta_map.insert(
            "codebaseIndexed".to_string(),
            serde_json::json!(indexed_roots),
        );
        if summary.head_commit.is_some()
            && let Some(ref cwd) = session_cwd
            && summary.git_root_dir.as_deref().is_none_or(|root| {
                fuigo_workspace::session::git::find_git_root_from_path(cwd)
                    .ok()
                    .is_some_and(|current_root| current_root == std::path::Path::new(root))
            })
        {
            let mut git_scan_timer = crate::instrumentation_timer!("session.git_divergence");
            git_scan_timer.with_subphase(fuigo_telemetry::startup::Subphase::SessionGitScan);
            let cwd_path = cwd.as_path();
            let current_head =
                fuigo_workspace::session::git::git_cli(cwd_path, &["rev-parse", "HEAD"])
                    .await
                    .ok();
            if let Some(divergence) = fuigo_workspace::session::git::detect_head_divergence(
                summary.head_commit.as_deref(),
                summary.head_branch.as_deref(),
                current_head.as_deref(),
            ) {
                response_meta_map
                    .insert("gitDivergence".to_string(), serde_json::json!(divergence));
            }
        }
        if let Some(info) = code_restore_info {
            response_meta_map.insert("codeRestore".to_string(), info);
        }
        if let Some(running_prompt_id) = self
            .resident_handle(&session_id)
            .and_then(|h| h.current_prompt_id.lock().ok().and_then(|g| g.clone()))
        {
            response_meta_map.insert(
                "fuigo/runningPromptId".to_string(),
                serde_json::json!(running_prompt_id),
            );
        }
        let mut model_state = self.session_model_state(&session_id).await;
        // A saved pick the lists cannot change (a hidden row) lands before any prompt runs: report its model.
        if let Some(pending) = self.pending_model(&session_id)
            && pending == summary.current_model_id
            && self.saved_model_is_pending(summary)
            && self.resolve_asked_model(&pending).is_ok()
        {
            model_state.current_model_id = pending;
        }
        self.insert_session_config_meta(
            &mut response_meta_map,
            &session_id,
            session_cwd
                .as_deref()
                .map(fuigo_paths::path_key)
                .unwrap_or_default(),
            summary.display_title_opt(),
            &model_state,
        );
        let applied_tool_overrides = {
            let cmd_tx = self
                .resident_handle(&session_id)
                .map(|handle| handle.cmd_tx.clone());
            match cmd_tx {
                Some(cmd_tx) => read_applied_tool_overrides(&cmd_tx).await,
                None => {
                    tracing::warn!(
                        session_id = %session_id.0,
                        "session/load toolOverrides echo: session handle not found"
                    );
                    None
                }
            }
        };
        insert_applied_tool_overrides(&mut response_meta_map, applied_tool_overrides.as_ref());
        let response_meta = serde_json::Value::Object(response_meta_map);
        (model_state, response_meta)
    }
    pub(super) async fn resume_session_inner(
        &self,
        args: acp::ResumeSessionRequest,
    ) -> Result<acp::ResumeSessionResponse, acp::Error> {
        tracing::info!(session_id = %args.session_id.0, "session/resume");
        if !args.additional_directories.is_empty() {
            return Err(crate::acp_error::invalid_params(RESUME_REFUSES_EXTRA_DIRS));
        }
        if crate::agent::chat_modes::process_chat_mode_enabled()
            || ChatKindClaim::from_meta(args.meta.as_ref()).resolve(self, &args.session_id)
                == SessionKind::Chat
        {
            return Err(crate::acp_error::invalid_params(RESUME_REFUSES_CHAT));
        }
        let loaded = self
            .attach_session(load_request_for_resume(args), AttachOperation::Resume)
            .await?;
        Ok(acp::ResumeSessionResponse::new()
            .modes(loaded.modes)
            .models(loaded.models)
            .config_options(loaded.config_options)
            .meta(loaded.meta))
    }
    /// Closing an inactive session succeeds: the spec permits either, and closes race disconnect-driven eviction routinely.
    pub(super) async fn close_session_inner(
        &self,
        args: acp::CloseSessionRequest,
    ) -> Result<acp::CloseSessionResponse, acp::Error> {
        let outcome = self
            .close_session_for(&args.session_id, args.meta.as_ref())
            .await;
        tracing::info!(
            session_id = %args.session_id.0,
            ?outcome,
            "session/close"
        );
        let mut meta = acp::Meta::new();
        meta.insert(
            "fuigo/closeOutcome".to_string(),
            serde_json::json!(outcome.wire_str_for(self.close_timeout_client())),
        );
        Ok(acp::CloseSessionResponse::new().meta(meta))
    }
}
impl MvpAgent {
    /// W-CLI-07. Start (once per agent) the task that moves live sessions off a model a catalog update removed.
    /// Started when a session actor is spawned (new or loaded), on the agent's `LocalSet`; bound to the agent, so it
    /// ends with it.
    pub(super) fn ensure_catalog_drop_watcher(&self) {
        if self.catalog_drop_watcher_started.replace(true) {
            return;
        }
        let mut reloads = self.models_manager.subscribe_catalog_reload();
        self.spawn_bound(move |agent_ref| {
            Box::pin(async move {
                // The last real catalog. A model is removed when that one listed it and the new one does not.
                let mut previous = agent_ref.get().real_catalog();
                while reloads.changed().await.is_ok() {
                    let agent = agent_ref.get();
                    // A reset to the bundled catalog (sign-out) is not a removal: the model comes back with the next
                    // real one.
                    let Some(catalog) = agent.real_catalog() else {
                        continue;
                    };
                    if let Some(previous) = previous.as_ref() {
                        for session_id in agent.session_registry.resident_ids() {
                            agent
                                .switch_if_model_removed(&session_id, previous, &catalog)
                                .await;
                        }
                    }
                    previous = Some(catalog);
                }
            })
        });
    }

    /// The user picked this session's model (`session/set_model`, or a model named at `session/new`), so a
    /// catalog drop blocks it instead of switching it. A default model is not pinned; a resumed one is if it was.
    pub(crate) async fn pin_session_model(&self, session_id: &acp::SessionId) {
        self.pinned_model_sessions
            .borrow_mut()
            .insert(session_id.clone());
        // Written on every user pick (the patch is idempotent), so a failed write is retried by the next one.
        self.persist_model_pin(session_id, true).await;
    }

    /// The session's `last_switch_auto` is kept in the session summary, so a resume keeps the cap.
    pub(crate) async fn persist_switch_auto(&self, session_id: &acp::SessionId, auto: bool) {
        let Some(handle) = self.resident_handle(session_id) else {
            return;
        };
        if let Err(error) = crate::session::persistence::write_auto_window(&handle.info, auto).await {
            tracing::warn!(
                session_id = %session_id.0,
                ?error,
                "could not record the switch origin in the session summary; it is queued for the next summary write"
            );
        }
    }

    /// The pin is kept in the session summary, so it survives resume.
    async fn persist_model_pin(&self, session_id: &acp::SessionId, pinned: bool) {
        let Some(handle) = self.resident_handle(session_id) else {
            return;
        };
        if let Err(error) =
            crate::session::persistence::write_model_pinned(&handle.info, pinned).await
        {
            tracing::warn!(
                session_id = %session_id.0,
                ?error,
                "could not record the model pin in the session summary"
            );
        }
    }

    fn require_session_model(&self, id: &acp::SessionId, model: &acp::ModelId) {
        self.pinned_model_sessions.borrow_mut().insert(id.clone());
        self.set_stands_in(id, true);
        self.session_registry.set_unavailable_model(id, model.clone());
    }

    pub(crate) fn model_selected(&self, id: &acp::SessionId, model: &acp::ModelId) {
        self.set_stands_in(id, false);
        if self.session_model_pinned(id) && self.session_registry.unavailable_model(id).as_ref() == Some(model) {
            self.session_registry.take_unavailable_model(id);
        }
    }

    pub(crate) fn session_model_pinned(&self, session_id: &acp::SessionId) -> bool {
        self.pinned_model_sessions.borrow().contains(session_id)
    }

    fn real_catalog(&self) -> Option<indexmap::IndexMap<String, crate::agent::config::ModelEntry>> {
        self.models_manager
            .has_fetched_real_catalog()
            .then(|| self.models_manager.models())
    }

    /// The live half of [`fallback_for_unavailable`](crate::agent::models::fallback_for_unavailable): the same
    /// decision as at load, applied from the next turn. The switch is an automatic one, so the PreModelSwitch hooks
    /// fire and `ask` counts as a refusal; a refusal, a pinned model (refused by `apply`), or no same-family
    /// model takes today's blocked path.
    async fn switch_if_model_removed(
        &self,
        session_id: &acp::SessionId,
        previous: &indexmap::IndexMap<String, crate::agent::config::ModelEntry>,
        catalog: &indexmap::IndexMap<String, crate::agent::config::ModelEntry>,
    ) {
        // Already blocked: the prompt path restores the model when it returns.
        if self.session_registry.unavailable_model(session_id).is_some() {
            return;
        }
        // A load in flight decides the model itself (`restore_persisted_model`); judge what it settles on.
        self.wait_for_in_flight_session_load(session_id).await;
        let Some(handle) = self.resident_handle(session_id) else {
            return;
        };
        let current = handle.model_id;
        // Only a removal counts. A model outside the catalog (a custom id) or still listed (hidden, or not offered to
        // this sign-in) is left alone.
        if crate::agent::models::resolve_catalog_key(catalog, &current).is_some()
            || crate::agent::models::resolve_catalog_key(previous, &current).is_none()
        {
            return;
        }
        let fallback = crate::agent::models::fallback_for_unavailable(
            &current,
            catalog,
            &self.models_manager.available(),
        );
        let blocked = match fallback {
            Fallback::Keep(_) | Fallback::Unverified => return,
            Fallback::Blocked(_) => true,
            Fallback::SameFamily(fallback) => {
                let switched = crate::agent::handlers::model_switch::apply(
                    self,
                    acp::SetSessionModelRequest::new(session_id.clone(), fallback.clone()),
                    crate::agent::handlers::model_switch::SwitchEffort::Preserve,
                    crate::agent::handlers::model_switch::SwitchContextWindow::Preserve,
                    crate::agent::handlers::model_switch::ConfigNotice::Skip,
                    Some(crate::session::ModelSwitchOrigin::Auto),
                )
                .await;
                match switched {
                    Ok(_) => {
                        tracing::warn!(
                            session_id = %session_id.0,
                            previous = %current.0,
                            new = %fallback.0,
                            "session model left the catalog, auto-switched within family"
                        );
                        let reason = format!(
                            "Model \"{}\" is no longer available for your account.",
                            current.0,
                        );
                        self.send_model_auto_switched(session_id, &current, &fallback, &reason)
                            .await;
                        false
                    }
                    Err(error) => {
                        tracing::warn!(
                            session_id = %session_id.0,
                            previous = %current.0,
                            new = %fallback.0,
                            ?error,
                            "session model left the catalog and the automatic switch was refused"
                        );
                        true
                    }
                }
            }
        };
        if blocked {
            // Judged again under the switch lock. A user who already moved the session off the removed model
            // keeps it: neither blocked nor told.
            {
                let _switch = self.config_mutation_lock(session_id).lock_owned().await;
                // Nor is a session whose model came back to the catalog meanwhile.
                if self
                    .resident_handle(session_id)
                    .is_none_or(|now| now.model_id != current)
                    || crate::agent::models::resolve_catalog_key(
                        &self.models_manager.models(),
                        &current,
                    )
                    .is_some()
                {
                    return;
                }
                self.session_registry
                    .set_unavailable_model(session_id, current.clone());
            }
            fuigo_telemetry::unified_log::warn(
                "session model left the catalog, no switch: blocking prompts for this session",
                Some(session_id.0.as_ref()),
                Some(serde_json::json!({ "model": current.0.as_ref() })),
            );
            // A pinned session gets the R-101 (1) wording, as at its next prompt.
            let reason = if self.session_model_pinned(session_id) {
                format!("Model \"{}\" is no longer available; choose a model.", current.0)
            } else {
                format!(
                    "Model \"{}\" is no longer available. Please start a new session.",
                    current.0,
                )
            };
            self.send_model_auto_switched(
                session_id,
                &current,
                &acp::ModelId::new(String::new()),
                &reason,
            )
            .await;
        }
    }
}
/// Reshape a resume into the load request that backs it.
/// Policy is not encoded here: it rides on [`AttachOperation::Resume`].
/// A client thus cannot spoof it, and a reader does not have to trace a `_meta` key to find it.
pub(super) fn load_request_for_resume(args: acp::ResumeSessionRequest) -> acp::LoadSessionRequest {
    let acp::ResumeSessionRequest {
        session_id,
        cwd,
        mcp_servers,
        meta,
        ..
    } = args;
    acp::LoadSessionRequest::new(session_id, cwd)
        .mcp_servers(mcp_servers)
        .meta(meta.unwrap_or_default())
}
/// `_meta` of a session's open answer: the model asked for and not confirmed yet. The current model is the one in effect.
pub(super) const PENDING_MODEL_META_KEY: &str = "fuigo/pendingModel";
/// Marks a session as still announcing its startup config notices while alive (see `MvpAgent::sessions_announcing`).
struct SessionAnnouncing {
    set: Rc<RefCell<std::collections::HashMap<acp::SessionId, fuigo_config::key_naming::NoticeScope>>>,
    session_id: acp::SessionId,
}

impl SessionAnnouncing {
    fn enter(
        set: &Rc<RefCell<std::collections::HashMap<acp::SessionId, fuigo_config::key_naming::NoticeScope>>>,
        session_id: &acp::SessionId,
        scope: fuigo_config::key_naming::NoticeScope,
    ) -> Self {
        set.borrow_mut().insert(session_id.clone(), scope);
        Self { set: set.clone(), session_id: session_id.clone() }
    }
}

impl Drop for SessionAnnouncing {
    fn drop(&mut self) {
        self.set.borrow_mut().remove(&self.session_id);
    }
}

#[cfg(test)]
mod session_kind_claim_tests {
    use super::parse_client_session_kind;
    use agent_client_protocol as acp;
    fn meta(kind: serde_json::Value) -> acp::Meta {
        let mut m = acp::Meta::new();
        m.insert("sessionKind".into(), kind);
        m
    }
    #[test]
    fn absent_or_untyped_kind_is_none() {
        assert_eq!(parse_client_session_kind(None).unwrap(), None);
        assert_eq!(
            parse_client_session_kind(Some(&acp::Meta::new())).unwrap(),
            None
        );
        assert_eq!(
            parse_client_session_kind(Some(&meta(serde_json::json!(7)))).unwrap(),
            None
        );
    }
    #[test]
    fn headless_is_the_only_accepted_claim() {
        assert_eq!(
            parse_client_session_kind(Some(&meta(serde_json::json!("headless")))).unwrap(),
            Some("headless".to_owned())
        );
        let mut snake = acp::Meta::new();
        snake.insert("session_kind".into(), serde_json::json!("headless"));
        assert_eq!(
            parse_client_session_kind(Some(&snake)).unwrap(),
            Some("headless".to_owned())
        );
    }
    #[test]
    fn reserved_subagent_claims_are_invalid_params() {
        for kind in [
            "subagent",
            "subagent_fork",
            "subagent_resume",
            "subagent_future",
        ] {
            let error = parse_client_session_kind(Some(&meta(serde_json::json!(kind))))
                .expect_err("reserved claims must be rejected");
            assert_eq!(error.code, acp::ErrorCode::InvalidParams, "{kind}");
        }
    }
    #[test]
    fn unknown_non_reserved_claims_are_ignored() {
        for kind in ["fork", "worktree", "future"] {
            assert_eq!(
                parse_client_session_kind(Some(&meta(serde_json::json!(kind)))).unwrap(),
                None,
                "{kind} must not be stamped"
            );
        }
    }
}
#[cfg(test)]
mod session_cwd_key_tests {
    use super::session_info_for;
    use agent_client_protocol as acp;
    use fuigo_paths::AbsPathBuf;

    /// Two folders whose names differ only in bytes that are not UTF-8 share one lossy spelling. Their sessions must
    /// still land in separate history buckets, so `--continue` in one never resumes the other's session.
    #[cfg(target_os = "linux")]
    #[test]
    fn non_utf8_twin_folders_get_separate_session_buckets() {
        use std::os::unix::ffi::OsStringExt as _;
        let id = acp::SessionId::new("twin");
        let twin = |name: &[u8]| {
            let mut raw = b"/w/".to_vec();
            raw.extend_from_slice(name);
            let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(raw));
            session_info_for(&id, &AbsPathBuf::new(path).unwrap())
        };
        let (ff, fe) = (twin(b"a\xffb"), twin(b"a\xfeb"));
        assert_ne!(ff.cwd, fe.cwd);
        assert_ne!(
            crate::session::persistence::session_dir(&ff),
            crate::session::persistence::session_dir(&fe)
        );
    }

    /// Pin: a UTF-8 folder's session key is its plain spelling, exactly as before, so no history bucket moves.
    #[test]
    fn utf8_folder_session_key_is_unchanged() {
        let dir = crate::test_support::abs_tmp().join("plain dir");
        let info = session_info_for(
            &acp::SessionId::new("plain"),
            &AbsPathBuf::new(dir.clone()).unwrap(),
        );
        assert_eq!(info.cwd, dir.to_str().unwrap());
    }

    /// Pin: what a session in a UTF-8 folder stores, and where, is spelled out here so no release moves or rewrites it.
    #[cfg(unix)]
    #[test]
    fn utf8_folder_session_files_are_unchanged() {
        let info = session_info_for(
            &acp::SessionId::new("plain"),
            &AbsPathBuf::new(std::path::PathBuf::from("/w/plain d\u{e9}r")).unwrap(),
        );
        let dir = crate::session::persistence::session_dir(&info);
        assert!(
            dir.ends_with("sessions/%2Fw%2Fplain%20d%C3%A9r/plain"),
            "{}",
            dir.display()
        );
        let summary =
            crate::session::persistence::Summary::new(&info, acp::ModelId::new("m")).unwrap();
        assert_eq!(
            serde_json::to_value(&summary).unwrap()["info"],
            serde_json::json!({ "id": "plain", "cwd": "/w/plain d\u{e9}r" })
        );
    }
}
