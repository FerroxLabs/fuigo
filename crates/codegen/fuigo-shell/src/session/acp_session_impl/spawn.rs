//! Session bring-up for `acp_session`: `spawn_session_actor` and the per-session OS thread (`SessionThread` / `spawn_session_on_thread`).
//! Also holds the MCP auto-restart wiring (`SessionRestartActions`).
#![allow(clippy::items_after_test_module)]
use super::*;
use crate::remote::DEFAULT_CONTEXT_WINDOW;
use fuigo_telemetry::region;
use fuigo_telemetry::region::Parent as SpanParent;
use fuigo_telemetry::subagent_spawn::phase_region_under;
/// Partition CLI `--allow` rules under the pin: a catch-all allow substitutes for the blocked `--yolo`, so drop it when `policy_block` is set.
/// Catch-all means `Allow(Any)` `*` / `**` plus a bare or match-all Bash/MCP/WebFetch grant (`resolution::is_catchall_allow`).
/// Every other rule is kept, and with no pin nothing is dropped.
/// Pure (no I/O) so the wiring is unit-testable; the caller surfaces `dropped`.
fn drop_cli_catchall_allows(
    rules: Vec<fuigo_workspace::permission::types::PermissionRule>,
    policy_block: Option<&'static str>,
) -> (
    Vec<fuigo_workspace::permission::types::PermissionRule>,
    Vec<fuigo_workspace::permission::types::PermissionRule>,
) {
    if policy_block.is_none() {
        return (rules, Vec::new());
    }
    let mut kept = Vec::with_capacity(rules.len());
    let mut dropped = Vec::new();
    for rule in rules {
        if fuigo_workspace::permission::resolution::is_catchall_allow(&rule) {
            dropped.push(rule);
        } else {
            kept.push(rule);
        }
    }
    (kept, dropped)
}
/// Build the per-session current-thread tokio runtime.
///
/// Construction acquires fds (epoll/kqueue, waker) and fails with `EMFILE`/`EAGAIN` under resource pressure.
/// This only caps the blocking pool; pre-warming is reserved for process-lifetime runtimes (`fuigo_tty_utils::runtime`).
pub(crate) fn build_session_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    fuigo_tty_utils::runtime::apply_blocking_pool(builder.enable_all()).build()
}
fn configured_memory_retrieval_mode(
    config: Option<&crate::config::MemoryConfig>,
) -> fuigo_telemetry::events::MemoryRetrievalMode {
    use fuigo_telemetry::events::MemoryRetrievalMode::*;
    match config.filter(|config| config.enabled) {
        None => Disabled,
        Some(config)
            if config
                .embedding
                .model
                .as_ref()
                .is_some_and(|model| !model.is_empty()) =>
        {
            Hybrid
        }
        Some(_) => FtsOnly,
    }
}
/// Choose the sampler's own 429 retry threshold for a session's inference path.
///
/// One 429 layer per role, never stacked, never zero.
/// A subagent with an active pacer (`pacer_max_attempts > 0`) paces 429s itself, so the sampler retry is disabled.
/// With the pacer off, the subagent falls back to the sampler retry, so disabling the pacer is a true rollback rather than zero 429 handling.
/// Main sessions always keep the sampler retry.
fn subagent_sampler_rate_limit_threshold(is_subagent: bool, pacer_max_attempts: u32) -> u32 {
    if is_subagent && pacer_max_attempts > 0 {
        fuigo_sampler::RATE_LIMIT_RETRY_DISABLED
    } else {
        fuigo_sampler::RATE_LIMIT_RETRY_THRESHOLD
    }
}
/// Prefer the model-resolved config; the separate argument remains for legacy spawn call sites.
fn session_max_retries_source(
    sampling_config_max_retries: Option<u32>,
    spawn_max_retries: Option<u32>,
) -> Option<u32> {
    sampling_config_max_retries.or(spawn_max_retries)
}
/// The sampling settings chat state budgets requests against; the model's request cap must be in them from the first message.
fn chat_state_sampling_config(
    sampling_config: &SamplingConfig,
    resolved_max_retries: u32,
    context_window: std::num::NonZeroU64,
) -> fuigo_sampling_types::SamplingConfig {
    fuigo_sampling_types::SamplingConfig {
        base_url: sampling_config.base_url.clone(),
        mtls_cert_dir: sampling_config.mtls_cert_dir.clone(),
        prompt_cache_ttl: sampling_config.prompt_cache_ttl,
        model: sampling_config.model.clone(),
        max_completion_tokens: sampling_config.max_completion_tokens,
        temperature: sampling_config.temperature,
        top_p: sampling_config.top_p,
        max_retries: Some(resolved_max_retries),
        rate_limit_retry_threshold: sampling_config.rate_limit_retry_threshold,
        api_backend: sampling_config.api_backend.clone(),
        extra_headers: sampling_config.extra_headers.clone(),
        query_params: sampling_config.query_params.clone(),
        env_http_headers: sampling_config.env_http_headers.clone(),
        context_window,
        max_request_bytes: sampling_config.max_request_bytes,
        reasoning_effort: sampling_config.reasoning_effort,
        reasoning_summary: sampling_config.reasoning_summary,
        stream_tool_calls: Some(sampling_config.stream_tool_calls),
    }
}
/// Whether this session keeps the MCP meta-tools `search_tool` and `use_tool`.
///
/// `AgentBuilder` drops both when this is false ("with none configured at session start they
/// are dead schema bytes in every request", `fuigo-agent/src/builder.rs`, pinned there by
/// `mcp_meta_tools_follow_the_configured_signal`). They are also the *only* way a session
/// reaches an MCP server at all: `McpState` is not handed to the builder, so a stripped pair
/// means no MCP tool can be called.
///
/// * `own_servers` - the session's own resolved local/client/managed list.
/// * `acp_servers` - in-process SDK servers registered over the gateway.
/// * `inherited_servers` - a subagent's share of its parent's already-connected pool.
///   A child does NOT get its servers only from its own definition's `mcpServers`:
///   `subagent::handle_request` runs the parent pool through `resolve_inherited_mcp_pool`,
///   and `McpInheritance` defaults to `All`, so by default the child imports every server
///   the parent already has connected (`plugin_agents_inherit_parent_mcp_pool_by_default`).
///   Those are live clients the child is meant to call, so they have to keep the pair that
///   reaches them - the import at the `McpState` build below happens after this gate and
///   cannot feed it.
/// * `presentation_mode` - `full`, `compact` or `adaptive`.
///
/// `adaptive` keeps the pair regardless of any server: `search_tool` is not only the MCP
/// discovery tool, it is also the native discovery channel (`scope=native`) that reveals a
/// deferred media schema, and `turn.rs` only enables the adaptive projection while
/// `search_tool` is advertised. Without that an adaptive session with no MCP server silently
/// degrades to `full` and advertises every media schema it was supposed to defer.
fn mcp_meta_tools_reachable(
    own_servers: usize,
    acp_servers: usize,
    inherited_servers: usize,
    presentation_mode: &str,
) -> bool {
    own_servers > 0 || acp_servers > 0 || inherited_servers > 0 || presentation_mode == "adaptive"
}

#[cfg(test)]
mod mcp_meta_tool_gate_tests {
    use super::mcp_meta_tools_reachable;

    #[test]
    fn a_session_that_can_reach_no_mcp_server_drops_the_meta_tools() {
        assert!(!mcp_meta_tools_reachable(0, 0, 0, "full"));
        assert!(!mcp_meta_tools_reachable(0, 0, 0, "compact"));
    }

    #[test]
    fn own_and_acp_declared_servers_each_keep_the_meta_tools() {
        assert!(mcp_meta_tools_reachable(1, 0, 0, "full"));
        assert!(mcp_meta_tools_reachable(0, 1, 0, "compact"));
    }

    /// A subagent inherits its parent's connected pool by default: `McpInheritance`
    /// derives `Default` as `All` (`fuigo-agent/src/config.rs`), `subagent::handle_request`
    /// runs it through `resolve_inherited_mcp_pool`, and
    /// `plugin_agents_inherit_parent_mcp_pool_by_default` pins that even plugin children
    /// get it. Those are live clients the child is meant to call, and `search_tool` /
    /// `use_tool` are the only route to them.
    #[test]
    fn an_inherited_parent_pool_keeps_the_meta_tools_that_reach_it() {
        assert!(mcp_meta_tools_reachable(0, 0, 2, "full"));
        assert!(mcp_meta_tools_reachable(0, 0, 2, "compact"));
    }

    /// Adaptive presentation needs `search_tool` as the native discovery channel even with
    /// no MCP server anywhere, or `turn.rs` never enables the adaptive projection.
    #[test]
    fn adaptive_presentation_keeps_the_native_discovery_channel_without_any_mcp_server() {
        assert!(mcp_meta_tools_reachable(0, 0, 0, "adaptive"));
    }
}

#[cfg(all(test, unix))]
#[path = "spawn_runtime_containment_tests.rs"]
mod runtime_containment_tests;
#[cfg(test)]
mod cli_catchall_drop_tests {
    use super::{configured_memory_retrieval_mode, drop_cli_catchall_allows};
    use fuigo_workspace::permission::resolution::YOLO_PIN_REASON_REQUIREMENTS;
    use fuigo_workspace::permission::rules::parse_permission_rule;
    use fuigo_workspace::permission::types::{PermissionRule, RuleAction, ToolFilter};
    fn allow(rule: &str) -> PermissionRule {
        parse_permission_rule(rule, RuleAction::Allow).expect("rule parses")
    }
    #[test]
    fn disabled_memory_config_has_disabled_retrieval_mode() {
        assert_eq!(
            configured_memory_retrieval_mode(Some(&crate::config::MemoryConfig {
                enabled: false,
                ..Default::default()
            })),
            fuigo_telemetry::events::MemoryRetrievalMode::Disabled
        );
    }
    /// Under the pin, CLI catch-all `--allow` rules (`*`, `**`) are dropped while a scoped rule (`Bash(touch *)`) survives.
    #[test]
    fn pin_drops_cli_catchalls_keeps_scoped() {
        let rules = vec![allow("*"), allow("Bash(touch *)"), allow("**")];
        let (kept, dropped) = drop_cli_catchall_allows(rules, Some(YOLO_PIN_REASON_REQUIREMENTS));
        assert_eq!(kept.len(), 1, "only the scoped Bash rule survives");
        assert_eq!(kept[0].tool, ToolFilter::Bash);
        assert_eq!(dropped.len(), 2, "both catch-alls are dropped");
    }
    /// Without the pin nothing is dropped, even catch-alls.
    #[test]
    fn no_pin_keeps_everything() {
        let rules = vec![allow("*"), allow("Bash(touch *)"), allow("**")];
        let (kept, dropped) = drop_cli_catchall_allows(rules, None);
        assert_eq!(kept.len(), 3);
        assert!(dropped.is_empty());
    }
    /// A bare `--allow Bash` and a `?*` Bash pattern allow arbitrary bash, the same grant as `--yolo`.
    /// The pin drops them while a scoped `Bash(git *)` survives.
    #[test]
    fn pin_drops_cli_bare_and_prefix_bash_keeps_scoped() {
        let rules = vec![
            allow("Bash"),        // bare {Allow, Bash, None}
            allow("Bash(?*)"),    // prefix-regime catch-all
            allow("Bash(git *)"), // scoped — survives
        ];
        let (kept, dropped) = drop_cli_catchall_allows(rules, Some(YOLO_PIN_REASON_REQUIREMENTS));
        assert_eq!(kept.len(), 1, "only the scoped Bash rule survives");
        assert_eq!(kept[0].pattern.as_deref(), Some("git *"));
        assert_eq!(dropped.len(), 2, "bare Bash and ?* are dropped");
        let rules = vec![allow("Bash"), allow("Bash(?*)"), allow("Bash(git *)")];
        let (kept, dropped) = drop_cli_catchall_allows(rules, None);
        assert_eq!(kept.len(), 3);
        assert!(dropped.is_empty());
    }
}
#[cfg(test)]
mod subagent_rate_limit_threshold_tests {
    #[test]
    fn chat_state_budgets_against_the_models_request_cap() {
        let cfg = fuigo_sampler::SamplerConfig {
            max_request_bytes: std::num::NonZeroU64::new(30_000_000),
            ..Default::default()
        };
        let chat = super::chat_state_sampling_config(&cfg, 2, std::num::NonZeroU64::MIN);
        assert_eq!(chat.max_request_bytes, cfg.max_request_bytes);
    }
    use super::{session_max_retries_source, subagent_sampler_rate_limit_threshold};
    use fuigo_sampler::{RATE_LIMIT_RETRY_DISABLED, RATE_LIMIT_RETRY_THRESHOLD};
    #[test]
    fn model_retry_budget_wins_over_legacy_spawn_budget() {
        assert_eq!(session_max_retries_source(Some(6), Some(3)), Some(6));
        assert_eq!(session_max_retries_source(Some(6), None), Some(6));
        assert_eq!(session_max_retries_source(None, Some(3)), Some(3));
    }
    #[test]
    fn main_session_always_keeps_sampler_retry() {
        assert_eq!(
            subagent_sampler_rate_limit_threshold(false, 0),
            RATE_LIMIT_RETRY_THRESHOLD
        );
        assert_eq!(
            subagent_sampler_rate_limit_threshold(false, 8),
            RATE_LIMIT_RETRY_THRESHOLD
        );
    }
    #[test]
    fn subagent_with_disabled_pacer_falls_back_to_sampler_retry() {
        assert_eq!(
            subagent_sampler_rate_limit_threshold(true, 0),
            RATE_LIMIT_RETRY_THRESHOLD
        );
    }
    #[test]
    fn subagent_with_active_pacer_disables_sampler_retry() {
        assert_eq!(
            subagent_sampler_rate_limit_threshold(true, 1),
            RATE_LIMIT_RETRY_DISABLED
        );
        assert_eq!(
            subagent_sampler_rate_limit_threshold(true, 8),
            RATE_LIMIT_RETRY_DISABLED
        );
    }
}
/// P42: the memory-embeddings static key is seeded from the spawn sampler, which may carry a session token
/// seeded for another destination (`seed_client_config_auth_if_available`, or the global fallback when model
/// resolution fails). Startup reindexing and the memory backend's static fallback send it to
/// `<base_url>/embeddings` without going through `reconstruct_full_config`, so re-check it here.
pub(super) fn memory_embed_api_key(
    sampling_config: &SamplingConfig,
    auth_manager: Option<&AuthManager>,
) -> Option<String> {
    crate::auth::session_delivery::withhold_session_bearer(
        sampling_config.api_key.clone(),
        &sampling_config.base_url,
        auth_manager,
        "memory_embeddings",
    )
}
/// Spawns a session actor and returns the session handle plus a receiver for permission events.
///
/// The permission events receiver should be used to collect telemetry about permission decisions (YOLO mode, user accept/reject) for upload to GCS.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
    name = "session.spawn",
    skip_all,
    fields(
        session_id = %session_info.id.0,
        client_type = ?client_type,
        start_type = if
        initial_prompt_texts.is_empty(){"new"}else{"resumed"},
    ),
)]
pub(crate) async fn spawn_session_actor(
    session_info: SessionInfo,
    gateway: GatewaySender,
    sampling_config: SamplingConfig,
    credentials: fuigo_chat_state::Credentials,
    auth_method_id: crate::agent::auth_method::SharedAuthMethodId,
    auth_manager: Option<Arc<AuthManager>>,
    attribution_callback: Option<fuigo_sampler::SharedAttributionCallback>,
    mut tool_context: ToolContext,
    mcp_servers: Vec<acp::McpServer>,
    initial_client_mcp_servers: crate::session::managed_mcp::ClientMcpSeed,
    mcp_meta_config_map: McpMetaConfigMap,
    parent_mcp_pool: Option<crate::session::mcp_servers::SharedMcpPool>,
    acp_mcp_servers: Vec<crate::session::mcp_servers::AcpServerEntry>,
    support_permission: bool,
    telemetry_enabled: bool,
    auto_update: Option<bool>,
    persistence: PersistenceHandle,
    mut conversation: Vec<ConversationItem>,
    rewind_points_path: Option<std::path::PathBuf>,
    initial_last_compaction: Option<usize>,
    initial_prompt_texts: Vec<String>,
    fs_notify_config: Option<ClientFsConfig>,
    initial_total_tokens: u64,
    mut startup_hints: StartupHints,
    client_type: ClientType,
    auto_compact_threshold: crate::session::AutoCompactThreshold,
    system_prompt_label: String,
    compaction_mode: fuigo_chat_state::CompactionMode,
    compaction_verbatim_input: bool,
    compaction_tool_choice: crate::util::config::CompactionToolChoice,
    two_pass_enabled: bool,
    buffering_settings: Option<BufferingSettings>,
    origin_client: Option<crate::http::OriginClientInfo>,
    codebase_indexes: std::sync::Arc<parking_lot::Mutex<CodebaseIndexManager>>,
    code_nav_enabled: bool,
    fs_watch_caps: fs_watch::FsWatchCapabilities,
    client_caps: crate::session::notifications::SessionClientCaps,
    feedback_proxy_url: Option<String>,
    feedback_user_token: Option<String>,
    feedback_alpha_test_key: Option<String>,
    deployment_key: Option<String>,
    client_terminal_capable: bool,
    client_fs_capable: bool,
    gateway_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    agent_definition: AgentDefinition,
    session_default_agent_profile: Option<String>,
    skills_config: SkillsConfig,
    preloaded_skills: Option<Vec<fuigo_tools::implementations::skills::types::SkillInfo>>,
    compat: CompatConfig,
    incremental_bash_output: bool,
    persisted_signals: Option<crate::session::signals::SessionSignals>,
    persisted_plan_mode: Option<crate::session::plan_mode::PlanModeSnapshot>,
    persisted_goal_mode: Option<crate::session::goal_tracker::GoalOrchestration>,
    persisted_workflow_runs: Vec<crate::session::workflow::store::RestoredWorkflowRun>,
    persisted_announcement_state: Option<crate::session::announcement_state::AnnouncementState>,
    memory_config: Option<crate::config::MemoryConfig>,
    loc_tracking_enabled: bool,
    feedback_flags: crate::session::feedback_manager::FeedbackFlags,
    managed_mcp_handle: crate::session::managed_mcp::ManagedMcpStateHandle,
    managed_mcp_proxy_base_url: String,
    session_model_id: acp::ModelId,
    session_yolo_mode: bool,
    session_auto_mode: bool,
    session_client_identifier: Option<String>,
    inference_idle_timeout_secs: u64,
    max_retries: Option<u32>,
    subagent_rate_limit_max_attempts: u32,
    web_search_sampling_config: Option<fuigo_sampler::SamplerConfig>,
    web_fetch_config: fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig,
    image_gen_config: fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig,
    video_gen_config: fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig,
    app_builder_deployer_config: fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig,
    write_file_enabled: bool,
    active_agent_messages_enabled: bool,
    subagent_model_inheritance: bool,
    goal_enabled: bool,
    background_workflows_enabled: bool,
    subagents_enabled: bool,
    subagents_max_depth: u32,
    workflow_max_concurrent_agents: usize,
    media_gen_batch_limits: fuigo_tools::media_gen_limits::MediaGenBatchLimits,
    ask_user_question_enabled: bool,
    client_hooks: crate::extensions::hooks::ClientHooks,
    prompt_display_cwd: Option<String>,
    subagent_toggle: std::collections::HashMap<String, bool>,
    persona_summaries: Vec<String>,
    prompt_audience: fuigo_agent::prompt::context::PromptAudience,
    role_instructions: Option<String>,
    persona_instructions: Option<String>,
    disable_web_search: bool,
    backend_tools_enabled: bool,
    respect_gitignore: bool,
    path_not_found_hints: bool,
    tool_params_json: crate::session::agent_rebuild::ResolvedToolParamsJson,
    plugin_registry: Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>>,
    plugin_registry_handle: Option<fuigo_agent::plugins::SharedPluginRegistryHandle>,
    models_manager: crate::agent::models::ModelsManager,
    inherited_permission_handle: Option<fuigo_workspace::permission::PermissionHandle>,
    api_key_provider: Option<fuigo_tools::types::SharedApiKeyProvider>,
    image_description_model: String,
    // The override registry and the notes its build produced (disk and plugin hooks), so `/hooks` shows them
    hook_registry_override: Option<(
        std::sync::Arc<fuigo_hooks::discovery::HookRegistry>,
        Vec<fuigo_hooks::error::HookError>,
    )>,
    workspace_ops: fuigo_workspace::WorkspaceOps,
    cli_permission_rules: Vec<fuigo_workspace::permission::types::PermissionRule>,
    launch_policy: Option<Arc<fuigo_workspace::permission::launch_policy::LaunchPolicy>>,
    todo_gate: bool,
    remote_settings: Option<crate::util::config::RemoteSettings>,
    laziness_debug_log: Option<std::path::PathBuf>,
    parent_terminal_backend: Option<
        std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>,
    >,
    parent_scheduler_handle: Option<
        fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle,
    >,
    max_turns: Option<usize>,
    forked_tool_override: Option<Vec<ToolSpec>>,
    is_chat_kind: bool,
    spawn_ctx: Option<fuigo_telemetry::subagent_spawn::SpawnPhaseContext>,
    sampling_gate: Option<Arc<tokio::sync::Semaphore>>,
    turn_owner_lock: Option<crate::session::turn_owner_lock::TurnOwnerLock>,
    session_writer: fuigo_session_writer::SessionWriter,
) -> Result<
    (
        SessionHandle,
        mpsc::UnboundedReceiver<PermissionEvent>,
        String,
        tokio::sync::oneshot::Receiver<()>,
    ),
    fuigo_agent::AgentBuildError,
> {
    if max_turns == Some(0) {
        return Err(fuigo_agent::AgentBuildError::InvalidConfig(
            "max_turns must be greater than 0".to_string(),
        ));
    }
    let wf_sid: String = session_info.id.0.to_string();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    if startup_hints.is_subagent {
        client_caps.register_child(&cmd_tx);
    }
    // The servers the session's own agent definition declares (`mcpServers` in agent.md) win over the disk/client
    // merge by name. A child session gets its definition's servers from the spawn that created it.
    let mut mcp_servers = mcp_servers;
    if !startup_hints.is_subagent {
        for notice in crate::session::agent_mcp::apply_agent_mcp_overlay(
            &mut mcp_servers,
            &agent_definition,
            tool_context.cwd.as_path(),
        ) {
            let _ = cmd_tx.send(SessionCommand::NotifyConfigNotice { notice });
        }
    }
    // MC-03: the one launch gate, on the exact list this session installs (after every overlay, subagents and forks
    // included). Held servers never reach `McpState::configs`; their notices go to the client, not the model.
    let admission =
        crate::session::mcp_admission::admit_off_reactor(wf_sid.clone(), mcp_servers).await;
    for notice in &admission.notices {
        let _ = cmd_tx.send(SessionCommand::NotifyConfigNotice {
            notice: notice.clone(),
        });
    }
    mcp_servers = crate::agent::folder_trust::installable_mcp_servers(
        startup_hints
            .parent_cwd
            .as_deref()
            .unwrap_or_else(|| tool_context.cwd.as_path()),
        admission.servers(),
    );
    tracing::info!(
        "Session '{}' created with {} MCP servers",
        session_info.id.0,
        mcp_servers.len()
    );
    let _ = support_permission;
    let owns_permission_manager = inherited_permission_handle.is_none();
    // Item 3 (S6.1 + feature off): a stored peer-influenced session resumed with the feature off keeps its guard.
    let mut guard_kept_feature_off = false;
    // This copy replaces the chat state's own at the end of the spawn, so a repair made only there is lost.
    // A child inherits its parent's calls that are still running; those were not lost with a process.
    if !startup_hints.is_subagent {
        fuigo_sampling_types::repair_dangling_tool_calls(
            &mut conversation,
            fuigo_sampling_types::DanglingToolCallReason::ProcessEnded,
        );
    }
    // S6.6: the integrity hold stored in the history (read here, before the history moves into the chat state).
    let integrity_hold_from_history = super::peer_admit::peer_integrity_hold_from_history(
        startup_hints.is_subagent,
        &conversation,
    );
    // S7: the carried denials and the sender's denial ring stored in the history (applied where the admission state is built).
    let peer_stored_state =
        super::peer_admit::PeerStoredState::from_history(startup_hints.is_subagent, &conversation);
    let peer_denial_log = tool_context.peer_influence.denials().clone();
    let (permissions, permission_events_rx, deny_read_globs) = if let Some(handle) =
        inherited_permission_handle
    {
        let (_dummy_tx, dummy_rx) = mpsc::unbounded_channel::<PermissionEvent>();
        let deny_read_globs = handle.deny_read_globs();
        (handle, dummy_rx, deny_read_globs)
    } else {
        let web_fetch_allowed_domains = match &web_fetch_config {
            WebFetchConfig::Enabled { params } => params.allowed_domains(),
            WebFetchConfig::Disabled => vec![],
        };
        let project_trusted =
            crate::agent::folder_trust::project_scope_allowed(tool_context.cwd.as_path());
        let yolo_pin = fuigo_workspace::permission::resolution::yolo_disabled_by_policy();
        let (cli_permission_rules, dropped_catchalls) =
            drop_cli_catchall_allows(cli_permission_rules, yolo_pin);
        if let Some(reason) = yolo_pin
            && !dropped_catchalls.is_empty()
        {
            tracing::warn!(
                reason,
                dropped = dropped_catchalls.len(),
                "CLI --allow catch-all ignored: always-approve is locked off"
            );
            if startup_hints.non_interactive {
                fuigo_tty_utils::cli_eprintln!(
                    "fuigo: --allow catch-all ignored: {}",
                    fuigo_tty_utils::untrusted(&reason)
                );
            }
        }
        // u35 t1 (design d2 §3.4): the inputs go to the manager too, which builds the same policy without the
        // project tier for a command whose folder is not trusted and rebuilds both when folder trust changes.
        let policy_inputs = fuigo_workspace::permission::resolution::SessionPolicyInputs {
            cwd: tool_context.cwd.as_path().to_path_buf(),
            cli_rules: cli_permission_rules,
            mode_hint: startup_hints.permission_mode.clone(),
            yolo_pin,
            session_policy: launch_policy.clone(),
        };
        let permission_config = fuigo_workspace::permission::resolution::resolve_session_policy(
            &policy_inputs,
            project_trusted,
        )
        .await;
        // W-SEC-05: the flag without a sandbox stops only the writes Fuigo parses; say so once.
        if let Some(warning) = crate::config::block_outside_without_sandbox_warning(
            permission_config
                .as_ref()
                .is_some_and(|c| c.block_writes_outside),
            fuigo_sandbox::requested_confinement_profile().is_some(),
            &crate::config::BLOCK_OUTSIDE_WARNED,
        ) {
            tracing::warn!("{warning}");
            if startup_hints.non_interactive {
                fuigo_tty_utils::cli_eprintln!("{warning}");
            }
        }
        let deny_read_globs = permission_config
            .as_ref()
            .map(fuigo_workspace::permission::resolution::deny_read_globs_from_config)
            .unwrap_or_default();
        // 1.0.36 item a (§5): a launch policy means standalone; its asks never go to the hub transport.
        let hub_permission = if fuigo_workspace::permission::launch_policy::governs(
            launch_policy.is_some(),
        ) {
            None
        } else if fuigo_workspace::permission::hitl_permission_live_enabled() {
            let server = match workspace_ops.workspace_handle() {
                Some(handle) => handle.hub_server_blocking().await,
                None => None,
            };
            let transport = server
                .and_then(|server| {
                    fuigo_workspace::permission::ToolServerPermissionTransport::from_session_id(
                        server,
                        session_info.id.0.as_ref(),
                    )
                })
                .map(|t| {
                    std::sync::Arc::new(t)
                        as std::sync::Arc<dyn fuigo_workspace::permission::PermissionHookTransport>
                });
            if transport.is_none() {
                tracing::debug!(
                    session_id = %session_info.id.0,
                    "hitl permission live enabled but no remote transport available; using local prompt"
                );
            }
            transport
        } else {
            None
        };
        let (permissions, permission_events_rx) =
            fuigo_workspace::permission::spawn_permission_manager_with_hub(
                session_info.id.clone(),
                gateway.clone(),
                tool_context.cwd.clone(),
                client_type,
                permission_config,
                deny_read_globs.clone(),
                web_fetch_allowed_domains,
                session_yolo_mode,
                session_client_identifier.clone(),
                crate::util::config::remember_tool_approvals_from_disk(),
                hub_permission,
            );
        permissions.set_session_policy_inputs(policy_inputs);
        // 1.0.36 item a: the session's own launch policy rides on the handle (subagents and workflows read it back) and
        // binds the id for this process, so a released session can't reload ungoverned. Binding here, before the actor is
        // registered, also makes an overlapping ungoverned request for the same id fail its registration step. A different
        // existing binding is never replaced; the registration step refuses this actor then.
        let permissions = match launch_policy {
            Some(policy) => {
                if let Err(error) = fuigo_workspace::permission::launch_policy::bind_session(
                    session_info.id.0.as_ref(),
                    policy.binding(),
                ) {
                    tracing::warn!(session_id = %session_info.id.0, %error, "launch policy binding refused");
                }
                permissions.with_launch_policy(Some(policy))
            }
            None => permissions,
        };
        // S6.1: the session's ONE peer-influenced flag is `tool_context.peer_influence` (a subagent's is the PARENT's, set from
        // its spawn context). It is handed to the permission handle below and to the hub session at `bind_local_session`;
        // no component creates a flag of its own.
        // Every path that builds an actor from stored history comes through here (load, resume, crash recovery, leader
        // restart, fork). The state comes from the stored history only: a `peer_message` item (or a carried marker) not
        // followed by a cleared marker. With the feature OFF it is restored too (the guard stays on, notice below).
        guard_kept_feature_off = super::peer_admit::restore_peer_influence(
            &tool_context.peer_influence,
            startup_hints.is_subagent,
            crate::session::peer_message::peer_messaging_enabled(),
            &conversation,
        );
        let permissions = permissions.with_peer_influence(tool_context.peer_influence.clone());
        if startup_hints.client_prompts {
            permissions.outside_guard().set_client_prompts();
        }
        if crate::util::config::auto_mode_session_active(
            crate::util::config::auto_permission_mode_enabled_from_disk(),
            session_auto_mode,
            session_yolo_mode,
        ) {
            permissions.set_auto_mode(true);
            refresh_classifier_transcript(&permissions, &conversation);
        }
        (permissions, permission_events_rx, deny_read_globs)
    };
    let hook_agent = startup_hints.hook_agent;
    if hook_agent {
        super::hook_dispatch::warn_hook_output_limit(sampling_config.subscription);
    }
    let initial_prompt_index = conversation
        .iter()
        .filter(|item| {
            matches!(item, ConversationItem::User(_)) && !item.is_peer_influence_marker()
        })
        .count();
    let initial_conversation_len = conversation.len();
    let title_session_dir = crate::session::persistence::session_dir(&session_info);
    let initial_native_presentation =
        crate::session::tool_presentation::NativePresentation::load(&title_session_dir);
    let title_refresh_watermark =
        crate::session::helpers::session_summary::load_title_refresh_watermark(&title_session_dir);
    let title_refresh_turns_at_spawn =
        crate::session::helpers::session_recap::main_turn_count(&conversation);
    let initial_last_recap_main_turn = crate::session::helpers::session_recap::load_recap_watermark(
        &crate::session::persistence::session_dir(&session_info),
    );
    let initial_user_count = initial_prompt_index.saturating_sub(1) as u32;
    let initial_assistant_count = conversation
        .iter()
        .filter(|item| matches!(item, ConversationItem::Assistant(_)))
        .count() as u32;
    let (initial_tool_call_count, initial_tools_used, initial_models_used) =
        if persisted_signals.is_none() {
            let mut tool_call_count: u32 = 0;
            let mut tools_used = std::collections::HashSet::new();
            let mut models_used = std::collections::HashSet::new();
            for item in &conversation {
                if let ConversationItem::Assistant(assistant) = item {
                    tool_call_count += assistant.tool_calls.len() as u32;
                    for tc in &assistant.tool_calls {
                        tools_used.insert(tc.name.clone());
                    }
                    if let Some(model_id) = &assistant.model_id {
                        models_used.insert(model_id.clone());
                    }
                }
            }
            (
                tool_call_count,
                tools_used.into_iter().collect::<Vec<_>>(),
                models_used.into_iter().collect::<Vec<_>>(),
            )
        } else {
            (0, Vec::new(), Vec::new())
        };
    let primary_model_id = sampling_config.model.clone();
    let web_search_domains = if disable_web_search {
        None
    } else {
        crate::util::config::resolve_web_search_domains_from_disk()
    };
    let web_search_config = if disable_web_search {
        fuigo_tools::implementations::WebSearchConfig::Disabled
    } else if let Some(mut cfg) = web_search_sampling_config {
        crate::tools::config::tag_web_search(&mut cfg, startup_hints.is_subagent);
        if let Some(api_key) = cfg.api_key {
            fuigo_tools::implementations::WebSearchConfig::Enabled {
                api_key,
                base_url: cfg.base_url,
                model: cfg.model,
                extra_headers: cfg.extra_headers,
                alpha_test_key: credentials.alpha_test_key.clone(),
                allowed_domains: web_search_domains
                    .as_ref()
                    .and_then(|o| o.allowed_domains.clone()),
                excluded_domains: web_search_domains
                    .as_ref()
                    .and_then(|o| o.excluded_domains.clone()),
            }
        } else {
            tracing::warn!("web_search disabled: resolved config has no API key");
            fuigo_tools::implementations::WebSearchConfig::Disabled
        }
    } else {
        tracing::warn!("web_search disabled: configured model could not be resolved");
        fuigo_tools::implementations::WebSearchConfig::Disabled
    };
    let embed_base_url = sampling_config.base_url.clone();
    let embed_api_key = memory_embed_api_key(&sampling_config, auth_manager.as_deref());
    let session_pruning_config: crate::config::PruningConfig = memory_config.as_ref().map_or_else(
        || crate::config::PruningConfig {
            enabled: false,
            ..Default::default()
        },
        |mc| mc.pruning.clone(),
    );
    let context_window_selection = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let context_window_override = std::env::var("FUIGO_DEBUG_CONTEXT_WINDOW")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .and_then(std::num::NonZeroU64::new);
    let baseline_context_window = std::num::NonZeroU64::new(sampling_config.context_window)
        .unwrap_or_else(|| {
            std::num::NonZeroU64::new(DEFAULT_CONTEXT_WINDOW)
                .expect("DEFAULT_CONTEXT_WINDOW is non-zero")
        });
    if let Some(cw) = context_window_override {
        tracing::warn!(
            override_context_window = cw.get(),
            original_context_window = baseline_context_window.get(),
            "FUIGO_DEBUG_CONTEXT_WINDOW override active"
        );
    }
    let retry_limit = session_max_retries_source(sampling_config.max_retries, max_retries);
    let resolved_max_retries = fuigo_sampler::resolve_max_retries(retry_limit);
    let chat_state_sampling_config = chat_state_sampling_config(
        &sampling_config,
        resolved_max_retries,
        context_window_override.unwrap_or(baseline_context_window),
    );
    let window = chat_state_sampling_config.context_window.get();
    let auto_compact_threshold_percent =
        auto_compact_threshold.effective(window, startup_hints.non_interactive);
    let actor_pruning_config = fuigo_chat_state::PruningConfig {
        enabled: session_pruning_config.enabled,
        keep_last_n_turns: session_pruning_config.keep_last_n_turns,
        soft_trim_threshold: session_pruning_config.soft_trim_threshold,
        soft_trim_head: session_pruning_config.soft_trim_head,
        soft_trim_tail: session_pruning_config.soft_trim_tail,
        hard_clear_age_turns: session_pruning_config.hard_clear_age_turns,
    };
    let (chat_state_event_tx, chat_state_event_rx) = mpsc::unbounded_channel();
    let chat_state_handle = fuigo_chat_state::ChatStateActor::spawn_with_pruning(
        conversation.clone(),
        chat_state_sampling_config,
        actor_pruning_config,
        Box::new(super::chat_persistence::ChannelChatPersistence::new(
            persistence.tx.clone(),
        )),
        chat_state_event_tx,
        tokio_util::sync::CancellationToken::new(),
    );
    if (!initial_prompt_texts.is_empty()
        || initial_total_tokens > 0
        || initial_last_compaction.is_some())
        && let Some(mut snap) = chat_state_handle.snapshot().await
    {
        snap.prompt_index = initial_prompt_texts.len();
        snap.prompt_texts = initial_prompt_texts;
        if initial_total_tokens > 0 {
            snap.total_tokens = initial_total_tokens;
        }
        snap.last_compaction_prompt_index = initial_last_compaction;
        chat_state_handle.restore_snapshot(snap);
    }
    chat_state_handle.update_credentials(credentials);
    let state = TokioMutex::new(State {
        running_task: None,
        finalization_gate: Default::default(),
        pending_inputs: VecDeque::new(),
        edit_holds: HashMap::new(),
        withdrawn_ids: Vec::new(),
        pending_notifications: Vec::new(),
        scheduled_file_reminders: Default::default(),
        notifications_suppressed: false,
        rewindable: false,
        front_message_committed: false,
        hook_block_hold: Default::default(),
        nudges_used_this_session: 0,
    });
    let mcp_strategy = startup_hints.resolve_mcp_strategy();
    let file_state_tracker = Arc::new(match rewind_points_path {
        Some(path) => FileStateTracker::with_lazy_source(path),
        None => FileStateTracker::new(),
    });
    let file_state_handle = FileStateHandle::new(file_state_tracker.clone());
    let task_completion_reservations =
        fuigo_tools::reminders::task_completion::TaskCompletionReservations::default();
    let task_wake_suppressed =
        fuigo_tools::reminders::task_completion::TaskWakeSuppressed::default();
    tool_context.task_completion_reservations = Some(task_completion_reservations.clone());
    tool_context.task_wake_suppressed = Some(task_wake_suppressed.clone());
    let synthetic_trace_tx_shared: std::sync::Arc<
        std::sync::Mutex<
            Option<
                tokio::sync::mpsc::UnboundedSender<crate::upload::turn::SyntheticTurnTraceRequest>,
            >,
        >,
    > = std::sync::Arc::new(std::sync::Mutex::new(None));
    *synthetic_trace_tx_shared.lock().unwrap() = tool_context.synthetic_trace_tx.clone();
    tool_context.synthetic_trace_tx_shared = Some(synthetic_trace_tx_shared.clone());
    let mut tool_context = tool_context.with_file_state_handle(file_state_handle);
    let index_root_for_session =
        fuigo_workspace::session::git::find_git_root_from_path(tool_context.cwd.as_path())
            .unwrap_or_else(|_| tool_context.cwd.to_path_buf());
    let chat_state_handle_for_handle = chat_state_handle.clone();
    tool_context.hunk_tracker_handle = with_reject_writer(
        tool_context.hunk_tracker_handle.clone(),
        tool_context.cwd.to_path_buf(),
        file_state_tracker.clone(),
        persistence.tx.clone(),
    );
    let hunk_tracker_handle_for_bridge = tool_context.hunk_tracker_handle.clone();
    let hunk_tracker_handle = tool_context.hunk_tracker_handle.clone();
    let prompt_index_for_bridge = tool_context.prompt_index.clone();
    let plan_mode = {
        let session_dir = crate::session::persistence::session_dir(&session_info);
        let tracker = if let Some(snapshot) = persisted_plan_mode {
            crate::session::plan_mode::PlanModeTracker::from_snapshot(session_dir, snapshot)
        } else {
            crate::session::plan_mode::PlanModeTracker::new(session_dir)
        };
        Arc::new(parking_lot::Mutex::new(tracker))
    };
    let goal_was_restored = persisted_goal_mode.is_some();
    let goal_tracker = {
        let session_dir = crate::session::persistence::session_dir(&session_info);
        let tracker = if let Some(snapshot) = persisted_goal_mode {
            crate::session::goal_tracker::GoalTracker::from_snapshot(session_dir, snapshot)
        } else {
            crate::session::goal_tracker::GoalTracker::new(session_dir)
        }
        .with_writer(session_writer.clone());
        Arc::new(parking_lot::Mutex::new(tracker))
    };
    let restored_prompt_mode = plan_mode.lock().session_prompt_mode();
    let current_prompt_mode = Arc::new(parking_lot::Mutex::new(restored_prompt_mode));
    let turn_prompt_mode = Arc::new(parking_lot::Mutex::new(restored_prompt_mode));
    let task_output_tool_name = Arc::new(std::sync::OnceLock::new());
    let read_tool_name = Arc::new(std::sync::OnceLock::new());
    let queue_exit_reminder_on_approved_exit = Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::session::prompt_scope::register_session(&session_info.id.0, &tool_context.prompt_scope);
    let tools_notification_handle = crate::tools::notification_bridge::spawn_notification_bridge(
        crate::tools::notification_bridge::NotificationBridgeConfig {
            prompt_scope: tool_context.prompt_scope.clone(),
            gateway: gateway.clone(),
            session_id: session_info.id.clone(),
            hunk_tracker_handle: hunk_tracker_handle_for_bridge.clone(),
            file_state_tracker: file_state_tracker.clone(),
            prompt_index: prompt_index_for_bridge,
            cwd: tool_context.cwd.as_path().to_path_buf(),
            gateway_enabled: gateway_enabled.clone(),
            persistence: persistence.clone(),
            incremental_bash_output,
            plan_mode: plan_mode.clone(),
            current_prompt_mode: current_prompt_mode.clone(),
            turn_prompt_mode: turn_prompt_mode.clone(),
            session_cmd_tx: cmd_tx.clone(),
            task_completion_reservations: task_completion_reservations.clone(),
            task_wake_suppressed: task_wake_suppressed.clone(),
            synthetic_trace_tx: synthetic_trace_tx_shared.clone(),
            task_output_tool_name: task_output_tool_name.clone(),
            read_tool_name: read_tool_name.clone(),
            auto_wake_enabled: tool_context.auto_wake_enabled,
            queue_exit_reminder_on_approved_exit: queue_exit_reminder_on_approved_exit.clone(),
            goal_loop_active: tool_context.goal_loop_active_gate.clone(),
            background_tasks_snapshot_pending: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
    );
    let tool_context_for_handle = tool_context.clone();
    let cursor_harness = false;
    let terminal_backend_kind = select_terminal_backend_kind(
        startup_hints.is_subagent,
        parent_terminal_backend.is_some(),
        client_terminal_capable,
        tool_context.gateway.is_some(),
        cursor_harness,
    );
    // Shell snapshots are local only when commands run in this process's filesystem.
    let commands_on_client =
        commands_run_on_client(terminal_backend_kind, parent_terminal_backend.as_ref());
    let effective_cfg = matches!(
        terminal_backend_kind,
        TerminalBackendKind::LocalPersistent | TerminalBackendKind::LocalNonPersistent
    )
    .then(crate::config::load_effective_config)
    .transpose()
    .map_err(|_| {
        fuigo_agent::AgentBuildError::InvalidConfig(
            "failed to load effective subprocess configuration".to_string(),
        )
    })?;
    let resolve_search_shadows = || {
        let requirements = crate::config::load_merged_requirements();
        let (find_bfs, grep_ugrep) = crate::util::config::resolve_search_tools_enabled(
            requirements.as_ref(),
            effective_cfg.as_ref(),
            None,
        );
        fuigo_tools::computer::local::SearchShadowConfig {
            find_bfs,
            grep_ugrep,
        }
    };
    let shell_env_policy = crate::util::config::resolve_shell_env_policy(effective_cfg.as_ref())
        .map_err(|error| fuigo_agent::AgentBuildError::InvalidConfig(error.to_string()))?;
    let terminal_backend: std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend> =
        match terminal_backend_kind {
            TerminalBackendKind::ReuseParent => parent_terminal_backend
                .expect("ReuseParent is only selected when a parent backend is present"),
            TerminalBackendKind::AcpClient => {
                std::sync::Arc::new(crate::terminal::AcpTerminalAdapter::new(
                    tool_context.gateway.clone().unwrap(),
                    tool_context.session_id.clone().unwrap(),
                ))
                    as std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>
            }
            TerminalBackendKind::LocalPersistent => {
                std::sync::Arc::new(LocalTerminalBackend::new_local_with_persistent_shell(
                    resolve_search_shadows(),
                    shell_env_policy.clone(),
                    tool_context.process_scope.clone(),
                    // The per-command sandbox is the workspace daemon's seam; the in-process
                    // shell session runs its commands unwrapped
                    None,
                ))
            }
            TerminalBackendKind::LocalNonPersistent => {
                let login_shell_capture = crate::util::config::resolve_login_shell_capture(
                    remote_settings.as_ref().and_then(|r| r.login_shell_capture),
                );
                std::sync::Arc::new(LocalTerminalBackend::new_local_with_login_shell_capture(
                    resolve_search_shadows(),
                    login_shell_capture,
                    shell_env_policy.clone(),
                    tool_context.process_scope.clone(),
                    // The per-command sandbox is the workspace daemon's seam; the in-process
                    // shell session runs its commands unwrapped
                    None,
                ))
            }
        };
    if matches!(
        terminal_backend_kind,
        TerminalBackendKind::LocalPersistent | TerminalBackendKind::LocalNonPersistent
    ) {
        terminal_backend
            .warm_shell(tool_context.cwd.as_path())
            .await;
    }
    let fs_backend: std::sync::Arc<dyn fuigo_tools::computer::types::AsyncFileSystem> =
        if client_fs_capable && tool_context.gateway.is_some() {
            std::sync::Arc::new(fuigo_workspace::file_system::AcpFsAdapter::new(
                tool_context.gateway.clone().unwrap(),
                tool_context.session_id.clone().unwrap(),
            ))
        } else {
            std::sync::Arc::new(fuigo_tools::computer::local::LocalFs)
        };
    let bridge_state_path =
        crate::session::persistence::session_dir(&session_info).join("tool_state.json");
    let initial_agent_name = agent_definition.name.clone();
    let initial_agent_type = Some(initial_agent_name.clone());
    let compaction_policy = fuigo_agent::CompactionPolicy {
        auto_compact_threshold_percent: auto_compact_threshold_percent as u32,
        compact_model: None,
        memory_flush_enabled: memory_config.as_ref().is_some_and(|mc| mc.flush.enabled),
        wall_clock_budget_secs: crate::util::config::resolve_compaction_wall_clock_budget_secs(
            remote_settings
                .as_ref()
                .and_then(|r| r.compaction_wall_clock_budget_secs),
        ),
        two_pass_enabled,
    };
    let reminder_policy = resolve_reminder_policy(remote_settings.as_ref(), todo_gate);
    let (user_question_tx, user_question_rx) = tokio::sync::mpsc::unbounded_channel::<
        fuigo_tools::implementations::fuigo_build::ask_user_question::types::UserQuestionRequest,
    >();
    let attribution_callback_for_spec = auth_manager.as_ref().map(|am| {
        crate::auth::attribution::ShellAttribution::new_tool_callback(
            am.clone(),
            Some(session_info.id.0.to_string()),
        )
    });
    let memory_storage_for_session = memory_config.as_ref().filter(|mc| mc.enabled).map(|mc| {
        if mc.flat_memory_root
            && let Some(ref root) = mc.root_dir_override
        {
            return crate::session::memory::MemoryStorage::new_flat(
                tool_context.cwd.as_path(),
                root,
            )
            .with_global_enabled(mc.global_enabled);
        }
        crate::session::memory::MemoryStorage::new(
            tool_context.cwd.as_path(),
            mc.root_dir_override.as_deref(),
        )
        .with_global_enabled(mc.global_enabled)
    });
    let memory_initial_injection_config = memory_config
        .as_ref()
        .map_or_else(Default::default, |mc| mc.initial_injection.clone());
    let mut memory_backend_params_for_session: Option<crate::session::memory::MemoryBackendParams> =
        None;
    let mut memory_search_counter: Option<std::sync::Arc<std::sync::atomic::AtomicU64>> = None;
    let memory_backend_for_spec: Option<
        std::sync::Arc<dyn fuigo_tools::types::memory_backend::MemoryBackend>,
    > = if let Some(ref storage) = memory_storage_for_session {
        if let Err(e) = storage.ensure_initialized() {
            tracing::warn!(
                target: fuigo_telemetry::memory_log::TARGET,
                error = %e,
                "MEMORY_INIT: ensure_initialized failed, continuing without template files"
            );
        }
        {
            let gc_storage = storage.clone();
            let gc_max_age = memory_config.as_ref().map_or(30, |mc| mc.gc.max_age_days);
            let gc_span = region!(debug, "memory.gc", SpanParent::Root);
            tokio::task::spawn_blocking(move || {
                let _gc_span = gc_span;
                match gc_storage.gc(gc_max_age) {
                    Ok(removed) if removed > 0 => {
                        tracing::info!(
                            target: fuigo_telemetry::memory_log::TARGET,
                            removed,
                            "MEMORY_GC: cleaned orphaned workspace directories"
                        );
                    }
                    Err(e) => {
                        tracing::debug!(
                            target: fuigo_telemetry::memory_log::TARGET,
                            error = %e,
                            "MEMORY_GC: failed"
                        );
                    }
                    _ => {}
                }
            });
        }
        let watcher_config = memory_config
            .as_ref()
            .map(|mc| &mc.watcher)
            .cloned()
            .unwrap_or_default();
        let watcher = if watcher_config.enabled {
            crate::session::memory::watcher::MemoryFileWatcher::start_scoped(storage)
                .map(std::sync::Arc::new)
        } else {
            None
        };
        let embed_credentials = crate::auth::credential_provider::embedding_session_credentials(
            &embed_base_url,
            auth_manager.as_ref(),
            api_key_provider.clone(),
        );
        let params = crate::session::memory::MemoryBackendParams {
            session_id: session_info.id.to_string(),
            embed_config: memory_config.as_ref().map(|mc| mc.embedding.clone()),
            embed_base_url: embed_base_url.clone(),
            embed_api_key: embed_api_key.clone(),
            search_config: memory_config
                .as_ref()
                .map_or_else(Default::default, |mc| mc.search.clone()),
            watcher,
            stale_claim_secs: watcher_config.stale_claim_secs,
            index_config: memory_config
                .as_ref()
                .map_or_else(Default::default, |mc| mc.index.clone()),
            search_source: crate::session::memory::MemorySearchSource::Tool,
            observation_sink: std::sync::Arc::new(
                crate::session::memory_observation::TelemetryMemoryObservationSink {
                    session_id: session_info.id.to_string(),
                },
            ),
            embedding_credentials: embed_credentials,
        };
        let backend = crate::session::memory::MemoryBackendImpl::from_session_params(
            storage.clone(),
            &params,
        );
        memory_search_counter = Some(backend.search_counter.clone());
        let watcher_started = params.watcher.is_some();
        let backend: std::sync::Arc<dyn fuigo_tools::types::memory_backend::MemoryBackend> =
            std::sync::Arc::new(backend);
        memory_backend_params_for_session = Some(params);
        if watcher_config.enabled && !watcher_started {
            tracing::warn!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_INIT: watcher was configured but failed to start \
                 (directory may not exist or OS watcher unavailable)"
            );
        }
        tracing::info!(
            target: fuigo_telemetry::memory_log::TARGET,
            workspace = %storage.workspace_dir().display(),
            global = %storage.global_dir().display(),
            watcher_config_enabled = watcher_config.enabled,
            watcher_started,
            "MEMORY_INIT: storage + backend created"
        );
        let mc = memory_config.as_ref();
        let total_chunks = storage.total_chunk_count();
        fuigo_telemetry::session_ctx::log_event(
            fuigo_telemetry::memory_telemetry::MemorySessionInit {
                session_id: session_info.id.to_string(),
                memory_enabled: true,
                watcher_config_enabled: watcher_config.enabled,
                watcher_started,
                temporal_decay_enabled: mc.is_none_or(|c| c.search.temporal_decay.enabled),
                mmr_enabled: mc.is_some_and(|c| c.search.mmr.enabled),
                mmr_lambda: mc.map_or(0.7, |c| c.search.mmr.lambda),
                half_life_days: mc.map_or(30.0, |c| c.search.temporal_decay.half_life_days),
                embedding_dimensions: mc.map_or(1024, |c| c.embedding.dimensions),
                total_chunks,
                total_files: storage.list_memory_files().map_or(0, |f| f.len()),
                has_global_memory_md: storage.global_enabled()
                    && storage.global_memory_file().exists(),
                has_workspace_memory_md: storage.workspace_memory_file().exists(),
            },
        );
        Some(backend)
    } else {
        tracing::debug!(
            target: fuigo_telemetry::memory_log::TARGET,
            "MEMORY_INIT: memory disabled, no storage created"
        );
        None
    };
    let context_window_tokens = context_window_override
        .map(|c| c.get())
        .unwrap_or(sampling_config.context_window);
    let scheduler_background_loops = crate::util::config::resolve_scheduler_background_loops(
        remote_settings
            .as_ref()
            .and_then(|r| r.scheduler_background_loops),
    );
    let managed_gateway_tool_client = auth_manager.as_ref().map(|am| {
        fuigo_tools::types::resources::ManagedGatewayToolClient(Arc::new(
            ShellManagedGatewayToolClient {
                proxy_base_url: managed_mcp_proxy_base_url.clone(),
                auth_manager: am.clone(),
            },
        ))
    });
    let mcp_configured = mcp_meta_tools_reachable(
        mcp_servers.len(),
        acp_mcp_servers.len(),
        parent_mcp_pool.as_ref().map_or(0, |pool| pool.len()),
        &initial_native_presentation.mode(),
    );
    // Created before the MCP state so tool progress can ride the same ordered queue as the tool-call announcement.
    let (event_tx, event_rx) = mpsc::unbounded_channel::<SessionEvent>();
    let (mcp_state, admitted_mcp_servers) = {
        let mut state = McpState::new_with_meta(mcp_servers.clone(), mcp_meta_config_map);
        let admitted_mcp_servers = state.admitted_servers();
        state.set_progress_sink(Some(crate::tools::mcp_progress::progress_sink(
            event_tx.clone(),
            session_info.id.clone(),
            gateway_enabled.clone(),
            tool_context.prompt_scope.clone(),
        )));
        if let Some(ref pool) = parent_mcp_pool {
            state.import_shared_clients(pool);
            tracing::info!(
                session_id = %session_info.id.0,
                shared_clients = state.shared_clients.len(),
                "Imported shared MCP clients from parent pool"
            );
        }
        // P169 (Grok 4.7 #4): in-process SDK servers go through managed MCP policy like every other server.
        let acp_mcp_servers = crate::session::acp_mcp::admit_acp_mcp_servers(
            acp_mcp_servers,
            &fuigo_workspace::permission::resolution::managed_settings().mcp_allowlist,
        );
        if !acp_mcp_servers.is_empty() {
            let invoker = std::sync::Arc::new(crate::session::acp_mcp::GatewayAcpInvoker::new(
                gateway.clone(),
                session_info.id.0.to_string(),
            ));
            let acp_server_count = acp_mcp_servers.len();
            state.set_acp_servers(acp_mcp_servers, invoker);
            tracing::info!(
                session_id = %session_info.id.0,
                acp_mcp_servers = acp_server_count,
                "Registered in-process SDK MCP servers (fuigo/mcp/sdk_call)"
            );
        }
        (Arc::new(TokioMutex::new(state)), admitted_mcp_servers)
    };
    let rebuild_spec = std::sync::Arc::new(crate::session::agent_rebuild::AgentRebuildSpec {
        rule_cutoffs: crate::session::agent_rebuild::session_cutoffs(
            &session_info,
            &startup_hints,
            &session_writer,
        ),
        working_directory: tool_context.cwd.as_path().to_path_buf(),
        chat_state_handle: chat_state_handle.clone(),
        terminal_backend: terminal_backend.clone(),
        fs_backend: fs_backend.clone(),
        tools_notification_handle: tools_notification_handle.clone(),
        bridge_state_path: bridge_state_path.clone(),
        session_writer: Some(session_writer.clone()),
        inline_image_previews: fuigo_tools::types::resources::InlineImagePreviews(
            client_caps.inline_image_previews.clone(),
        ),
        session_env: tool_context.session_env.clone(),
        models_manager: models_manager.clone(),
        compaction_policy,
        reminder_policy,
        memory_enabled: memory_config.as_ref().is_some_and(|mc| mc.enabled),
        memory_global_path: memory_storage_for_session
            .as_ref()
            .filter(|s| s.global_enabled())
            .map(|s| s.global_memory_file().to_string_lossy().into_owned()),
        memory_workspace_path: memory_storage_for_session
            .as_ref()
            .map(|s| s.workspace_memory_file().to_string_lossy().into_owned()),
        memory_backend: memory_backend_for_spec,
        web_search_config: web_search_config.clone(),
        web_search_domains,
        backend_search: backend_tools_enabled,
        web_fetch_config: web_fetch_config.clone(),
        image_gen_config: image_gen_config.clone(),
        video_gen_config: video_gen_config.clone(),
        app_builder_deployer_config: app_builder_deployer_config.clone(),
        media_gen_batch_limits,
        write_file_enabled,
        active_agent_messages_enabled,
        subagent_model_inheritance,
        subagents_enabled,
        subagent_toggle: subagent_toggle.clone(),
        background_workflows_enabled,
        ask_user_question_enabled,
        persona_summaries: persona_summaries.clone(),
        prompt_audience,
        role_instructions: role_instructions.clone(),
        persona_instructions: persona_instructions.clone(),
        skills_config: skills_config.clone(),
        compat,
        context_window_tokens,
        prompt_working_directory: prompt_display_cwd.clone(),
        lsp: tool_context.lsp.clone(),
        plugin_registry: plugin_registry.clone(),
        api_key_provider: api_key_provider.clone(),
        attribution_callback: attribution_callback_for_spec,
        tool_params_json: tool_params_json.clone(),
        subagent_event_tx: tool_context.subagent_event_tx.clone(),
        subagent_coordinator_sender: tool_context.subagent_coordinator_sender.clone(),
        monitor_event_buffer: tool_context.monitor_event_buffer.clone(),
        user_question_tx: user_question_tx.clone(),
        subagent_depth: tool_context.subagent_depth,
        subagents_max_depth,
        session_id_str: session_info.id.0.to_string(),
        blocking_wait_depth: tool_context.blocking_wait_depth.clone(),
        parent_message_signal: Default::default(),
        respect_gitignore,
        path_not_found_hints,
        scheduler_background_loops,
        mcp_state: mcp_state.clone(),
        managed_gateway_tool_client: managed_gateway_tool_client.clone(),
        is_non_interactive: startup_hints.non_interactive,
        mcp_configured: mcp_configured.into(),
        system_prompt_label,
        owner_session_id: Some(session_info.id.0.to_string()),
        parent_scheduler_handle: if startup_hints.is_subagent {
            parent_scheduler_handle
        } else {
            None
        },
    });
    use fuigo_telemetry::subagent_spawn::SubagentSpawnPhase;
    let builder_started_at = std::time::Instant::now();
    let agent_build_span = spawn_ctx
        .as_ref()
        .map(|ctx| phase_region_under(SubagentSpawnPhase::AgentBuild, &ctx.parent));
    let (mut agent, agent_build_elapsed) = rebuild_spec
        .build_agent_with_initial_overrides(
            agent_definition,
            persisted_announcement_state
                .as_ref()
                .filter(|s| !s.announced_skill_names.is_empty())
                .map(|s| s.announced_skill_names.clone()),
            preloaded_skills,
        )
        .await
        .map_err(|e| {
            tracing::error!(
                session_id = %session_info.id.0,
                error = %e,
                "Agent building failed, please check your config"
            );
            e
        })?;
    drop(agent_build_span);
    let tool_setup_span = spawn_ctx
        .as_ref()
        .map(|ctx| phase_region_under(SubagentSpawnPhase::ToolSetup, &ctx.parent));
    let reservations_for_bridge = task_completion_reservations.clone();
    agent
        .tool_bridge()
        .update_resources_with(|resources| {
            resources.insert(reservations_for_bridge);
            resources.insert(task_wake_suppressed);
        })
        .await;
    let memory_retrieval_mode = configured_memory_retrieval_mode(memory_config.as_ref());
    let harness_metrics = if !startup_hints.is_subagent
        && (telemetry_enabled || fuigo_telemetry::external::is_active())
    {
        let plugin_names = plugin_registry
            .as_ref()
            .map(|reg| {
                reg.active_plugins()
                    .iter()
                    .map(|p| p.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        Some(super::telemetry::SessionHarnessMetrics {
            session_id: session_info.id.0.to_string(),
            client_identifier: session_client_identifier.clone(),
            model_id: session_model_id.0.to_string(),
            agent_name: initial_agent_name,
            permission_mode: if session_yolo_mode {
                fuigo_telemetry::enums::PermissionMode::AlwaysApprove
            } else if session_auto_mode
                && crate::util::config::auto_permission_mode_enabled_from_disk()
            {
                fuigo_telemetry::enums::PermissionMode::Auto
            } else {
                fuigo_telemetry::enums::PermissionMode::Ask
            },
            mcp_server_names: mcp_servers
                .iter()
                .map(|s| mcp_server_name(s).to_owned())
                .collect(),
            lsp_server_names: tool_context.lsp_server_names.clone(),
            memory_enabled: memory_config.as_ref().is_some_and(|config| config.enabled),
            memory_retrieval_mode,
            auto_update,
            cwd: tool_context.cwd.as_str().to_owned(),
            skill_names: agent.tool_bridge().skill_discovery_snapshot_names().await,
            compat,
            plugin_registry: plugin_registry.clone(),
            plugin_names,
        })
    } else {
        None
    };
    let resolved_task_output =
        fuigo_tools::reminders::task_completion::resolve_task_output_tool_name(agent.tool_bridge())
            .await;
    let resolved_read =
        fuigo_tools::reminders::task_completion::resolve_read_tool_name(agent.tool_bridge()).await;
    let resolved_scheduler_delete =
        fuigo_tools::reminders::task_completion::resolve_scheduler_delete_tool_name(
            agent.tool_bridge(),
        )
        .await;
    let resolved_scheduler_create =
        fuigo_tools::reminders::task_completion::resolve_scheduler_create_tool_name(
            agent.tool_bridge(),
        )
        .await;
    let _ = task_output_tool_name.set(resolved_task_output.clone());
    let _ = read_tool_name.set(resolved_read);
    tool_context.task_output_tool_name = resolved_task_output.unwrap_or_else(|| {
        fuigo_tools::reminders::task_completion::DEFAULT_TASK_OUTPUT_TOOL.to_string()
    });
    tool_context.scheduler_delete_tool_name = resolved_scheduler_delete;
    tool_context.scheduler_create_tool_name = resolved_scheduler_create;
    let scheduler_handle_for_handle =
        crate::session::LiveSchedulerHandle::new(toolset_scheduler_handle(&agent).await);
    if let Err(e) = workspace_ops.bind_local_session_governed(
        &session_info.id.0,
        tool_context.cwd.as_path().to_path_buf(),
        tool_context.hunk_tracker_handle.clone(),
        agent.tool_bridge().toolset(),
        None,
        tool_context.peer_influence.clone(),
        permissions.has_launch_policy(),
    ) {
        tracing::warn!(error = %e, "failed to bind local session toolset");
    }
    if let Some(ctx) = &spawn_ctx {
        ctx.timer
            .record(SubagentSpawnPhase::AgentBuild, agent_build_elapsed);
        ctx.timer.record(
            SubagentSpawnPhase::ToolSetup,
            builder_started_at
                .elapsed()
                .saturating_sub(agent_build_elapsed),
        );
    }
    drop(tool_setup_span);
    crate::waterfall::mark(&wf_sid, crate::waterfall::stage::SB_AGENT_BUILT);
    let system_prompt = agent.system_prompt().to_string();
    let mut prompt_context = agent.prompt_context().clone();
    prompt_context.normalize_for_persistence();
    save_prompt_context(&session_info, Some(&session_writer), &prompt_context);
    let is_subagent_spawn = startup_hints.is_subagent;
    let session_non_interactive = startup_hints.non_interactive;
    install_system_prompt(
        &mut conversation,
        &mut startup_hints.inherited_prefix_len,
        is_subagent_spawn,
        startup_hints.preserve_inherited_system,
        &system_prompt,
    );
    if !is_subagent_spawn {
        repair_legacy_browser_head(
            &mut conversation,
            &session_info,
            &agent,
            &system_prompt,
            tool_context.cwd.as_path(),
        )
        .await;
    }
    let built_trusted = agent.built_project_trusted();
    let head_withheld = conversation
        .iter()
        .any(ConversationItem::project_files_withheld);
    let delivered = head_withheld
        && built_trusted
        && deliver_at_open(
            &mut agent,
            &mut conversation,
            startup_hints.inherited_prefix_len,
            &compat,
            &session_info,
            Some(&session_writer),
            prompt_display_cwd.as_deref(),
            tool_context.cwd.as_path(),
        );
    // A trusted child in concise mode also gets the requestable block in its first message.
    let first_instructions = if is_subagent_spawn && built_trusted && !head_withheld {
        subagent_first_instructions(&agent, &session_info.cwd, prompt_display_cwd.as_deref()).await
    } else {
        agent.agents_md_user_reminder()
    };
    if !delivered
        && !startup_hints.preserve_inherited_system
        && !conversation_has_project_instructions(&conversation)
        && let Some(agents_md_reminder) = first_instructions
    {
        // F1: a summarized fork's background drops only the parent-rendered files this reminder carries, proven by marks.
        if is_subagent_spawn && built_trusted && !head_withheld {
            cut_fork_background_duplicates(
                &mut conversation,
                &agent.prompt_context().agents_md_files,
            );
        }
        let insert_at = conversation.len().min(1);
        conversation.insert(
            insert_at,
            ConversationItem::project_instructions(agents_md_reminder),
        );
        if let Some(ref mut len) = startup_hints.inherited_prefix_len {
            *len += 1;
        }
    }
    if is_subagent_spawn {
        // Marks the cut above did not consume (no reminder, or not cut) are spent: nothing later reads them.
        clear_fork_background_marks(&mut conversation);
    }
    // The invariants are in `withheld_instructions.rs`.
    let instructions_built_trusted = built_trusted && (delivered || !head_withheld);
    let withheld_pending = !instructions_built_trusted;
    // A new child gets no prefix: its reminder, if it has one, holds the bit, or else its first User item will.
    let head_holder_owed = !built_trusted && startup_hints.fresh_child && {
        let reminder = conversation.iter_mut().find(|item| {
            matches!(item, ConversationItem::User(user)
                if user.synthetic_reason == Some(SyntheticReason::ProjectInstructions))
        });
        match reminder {
            Some(item) => {
                item.mark_project_files_withheld();
                false
            }
            None => true,
        }
    };
    if let Some(section) = agent.agents_md_section()
        && should_set_classifier_project_instructions(
            owns_permission_manager,
            Some(section.as_str()),
        )
    {
        let body = agents_md_classifier_body(&section);
        if !body.is_empty() {
            permissions.set_project_instructions(Some(body));
        }
    }
    if let Some(ConversationItem::System(sys)) = conversation.first() {
        save_system_prompt(&session_info, Some(&session_writer), &sys.content);
    } else {
        save_system_prompt(&session_info, Some(&session_writer), &system_prompt);
    }
    let initial_prefix_carries_fallback_date = resumed_prefix_carries_fallback_date(
        agent
            .definition()
            .user_message_template
            .surfaces_local_date(),
        &conversation,
    );
    persist_chat_history_jsonl_sync(&session_info, Some(&session_writer), &conversation);
    let code_mode_enabled = crate::agent::config::code_mode_enabled();
    let code_mode_retained = super::code_mode::CodeMode::was_accepted(&conversation);
    let code_mode_bridge = agent.tool_bridge().clone();
    chat_state_handle.replace_conversation(conversation);
    let feedback_client = feedback_proxy_url.map(|base_url| {
        let mut client =
            crate::agent::feedback_client::FeedbackClient::new(base_url, feedback_user_token)
                .with_alpha_test_key(feedback_alpha_test_key)
                .with_deployment_key(deployment_key);
        if let Some(am) = auth_manager.as_ref() {
            client = client.with_auth_manager(am.clone());
        }
        client
    });
    let has_feedback_client = feedback_client.is_some();
    tracing::info!(
        session_id = %session_info.id.0,
        has_feedback_client = has_feedback_client,
        "Creating feedback manager"
    );
    let feedback_client_type = match client_type {
        ClientType::FuigoTUI => prod_mc_cli_chat_proxy_types::feedback_types::ClientType::Tui,
        ClientType::FuigoWeb => prod_mc_cli_chat_proxy_types::feedback_types::ClientType::Web,
        ClientType::Nebula => prod_mc_cli_chat_proxy_types::feedback_types::ClientType::Nebula,
        ClientType::Extension => {
            prod_mc_cli_chat_proxy_types::feedback_types::ClientType::Extension
        }
        ClientType::Generic => prod_mc_cli_chat_proxy_types::feedback_types::ClientType::Agent,
        ClientType::Desktop => prod_mc_cli_chat_proxy_types::feedback_types::ClientType::Desktop,
        ClientType::FuigoPager => prod_mc_cli_chat_proxy_types::feedback_types::ClientType::Tui,
    };
    let user_cfg = feedback_flags.user;
    let feedback_config = FeedbackManagerConfig {
        feedback_enabled: feedback_flags.enabled,
        telemetry_enabled,
        client_type: feedback_client_type,
        loc_tracking_enabled,
        user: user_cfg.clone(),
        ..Default::default()
    };
    if feedback_flags.enabled
        && let Some(user_cfg) = user_cfg
    {
        tokio::spawn(async move {
            let _ = crate::util::user_identity::cached_identity(Some(&user_cfg)).await;
        });
    }
    let feedback_manager = Arc::new(FeedbackManager::new(
        session_info.id.0.to_string(),
        feedback_client,
        feedback_config,
    ));
    let signals_handle = feedback_manager.signals_handle();
    if let Some(persisted) = persisted_signals {
        signals_handle.restore_signals(persisted);
    } else {
        signals_handle.seed_counts(
            initial_user_count,
            initial_assistant_count,
            initial_tool_call_count,
            initial_tools_used,
            initial_models_used,
        );
    }
    signals_handle.set_primary_model(&primary_model_id);
    signals_handle.set_tracing_config(inference_idle_timeout_secs);
    let sync_loop_cancel = if has_feedback_client {
        Some(tokio_util::sync::CancellationToken::new())
    } else {
        None
    };
    let force_compact = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let resolved_workspace_root =
        fuigo_workspace::session::git::find_git_root_from_path(&session_info.cwd_path())
            .ok()
            .map(|p| fuigo_paths::path_key(&p))
            .unwrap_or_else(|| session_info.cwd.clone());
    let current_prompt_id = std::sync::Arc::new(std::sync::Mutex::new(None));
    let pending_interactions: crate::session::pending_interaction::PendingInteractions =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let permissions_for_handle = permissions.clone();
    // The persistence actor's disk-full `retry_state` mirror is the one produced outside this
    // actor; give it the ordered queue so it cannot overtake answer text already generated.
    persistence.install_retry_status_mirror(event_tx.clone());
    let mut sampler_config_initial = sampling_config.clone();
    sampler_config_initial.idle_timeout_secs = Some(inference_idle_timeout_secs);
    let task_output_budgeted = tool_context.task_output_token_budget.is_some();
    let retry_only_before_output =
        task_output_budgeted || tool_context.sampler_retry_only_before_output;
    if retry_only_before_output {
        sampler_config_initial.doom_loop_recovery = None;
    }
    let sampler_retry_policy = fuigo_sampler::RetryPolicy {
        // The actor policy keeps Fuigo's 5-attempt default; only the source of an explicit budget changed
        max_retries: retry_limit.unwrap_or(5),
        rate_limit_retry_threshold: subagent_sampler_rate_limit_threshold(
            is_subagent_spawn,
            subagent_rate_limit_max_attempts,
        ),
        retry_only_before_output,
    };
    let (sampler_event_tx, sampler_event_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_sampler::SamplingEvent>();
    let sampler_handle = fuigo_sampler::SamplerActor::spawn(
        sampler_config_initial,
        sampler_retry_policy,
        sampler_event_tx,
    );
    let attribution_callback_for_handle = attribution_callback.clone();
    let agent_name_for_handle = initial_agent_type
        .as_deref()
        .unwrap_or(crate::agent::config::DEFAULT_AGENT_TYPE)
        .to_owned();
    let restricted_profile = agent.definition().profile_grant.is_some();
    let agent_tools =
        crate::session::agent_rebuild::reported_tool_names(agent.tool_bridge(), mcp_configured)
            .into();
    let allowed_subagent_types_for_handle = agent.definition().allowed_subagent_types.clone();
    let hook_discovery_errors: Vec<fuigo_hooks::error::HookError>;
    let plugins_trusted = startup_hints.plugins_trusted;
    let mut hooks_trusted = None;
    let built_hook_registry: Option<Arc<fuigo_hooks::discovery::HookRegistry>> =
        if let Some((override_reg, override_errors)) = hook_registry_override {
            hook_discovery_errors = override_errors;
            if startup_hints.is_subagent {
                // A subagent's override IS its parent's live registry: it inherits the parent's gate, never re-derives it
                Some(override_reg)
            } else {
                let cwd_path: &std::path::Path = &session_info.cwd_path();
                let project_trusted =
                    SessionActor::session_hook_trust(cwd_path, remote_settings.as_ref());
                hooks_trusted = Some(project_trusted);
                Some(SessionActor::revalidate_override_plugin_hooks(
                    override_reg,
                    plugin_registry_handle.as_ref(),
                    plugin_registry.clone(),
                    cwd_path,
                    project_trusted,
                ))
            }
        } else {
            let cwd_path: &std::path::Path = &session_info.cwd_path();
            let project_trusted =
                SessionActor::session_hook_trust(cwd_path, remote_settings.as_ref());
            hooks_trusted = Some(project_trusted);
            // The initial load includes the session's plugin hooks: before this, plugin hooks fired only after something triggered a reload
            // A subagent reaches this branch only when its parent fires no hooks at all, and it adds no plugin hooks of its own here:
            // hooks follow the parent's decision, whatever plugins the child's own folder registry holds
            let own_plugins = if startup_hints.is_subagent {
                None
            } else {
                SessionActor::plugins_for_initial_hooks(
                    plugin_registry_handle.as_ref(),
                    plugin_registry.clone(),
                    cwd_path,
                    project_trusted,
                )
            };
            let (registry, errors) = SessionActor::build_session_hook_registry(
                cwd_path,
                &rebuild_spec.compat,
                own_plugins.as_deref(),
                crate::util::hooks::HookTrust::new(project_trusted, startup_hints.headless_session),
            );
            for e in &errors {
                tracing::warn!(error = ?e, "hook loading error");
            }
            hook_discovery_errors = errors;
            if registry.is_empty() {
                None
            } else {
                tracing::info!(hook_count = registry.len(), "loaded hooks");
                Some(Arc::new(registry))
            }
        };
    let hook_registry_for_handle =
        crate::session::LiveHookRegistry::new(built_hook_registry.clone());
    let plugin_registry_for_handle =
        crate::session::LivePluginRegistry::new(plugin_registry.clone());
    let workspace_ops_for_handle = workspace_ops.clone();
    #[allow(clippy::arc_with_non_send_sync)]
    let mut _hook_load_errors: Vec<String> = hook_discovery_errors
        .iter()
        .map(|e| e.to_string())
        .collect();
    let upload_queue = Arc::new(std::sync::OnceLock::new());
    let (goal_update_tx, goal_update_rx) = tokio::sync::mpsc::unbounded_channel::<
        fuigo_tools::implementations::fuigo_build::update_goal::UpdateGoalEnvelope,
    >();
    crate::session::workflow::registry::warm_builtin_cache();
    let workflow_session_dir = crate::session::persistence::session_dir(&session_info);
    // Crash path: teardown never wrote `resume_status.json`, so rebuild it from what is left on disk
    // (scheduler state, running subagent metas, restored workflow runs, the goal) before the first prompt consumes it
    let resume_workflows: Vec<crate::session::resume_status::ResumeWorkflow> =
        persisted_workflow_runs
            .iter()
            .filter(|run| {
                use crate::session::workflow::tracker::WorkflowRunStatus;
                let status = run.manifest.state.status;
                status == WorkflowRunStatus::Active
                    || status == WorkflowRunStatus::Interrupted
                    || status.is_paused()
            })
            .map(|run| {
                let state = &run.manifest.state;
                crate::session::resume_status::ResumeWorkflow {
                    run_id: state.run_id.clone(),
                    objective: state.objective.clone(),
                }
            })
            .collect();
    let resume_goal = goal_tracker.lock().snapshot().and_then(|g| {
        use crate::session::goal_tracker::GoalStatus;
        if matches!(g.status, GoalStatus::Complete | GoalStatus::BudgetLimited) {
            None
        } else {
            Some(crate::session::resume_status::ResumeGoal {
                objective: g.objective.clone(),
            })
        }
    });
    if !startup_hints.is_subagent && !crate::session::resume_status::exists(&workflow_session_dir) {
        let snapshot = crate::session::resume_status::reconstruct_from_disk(
            &workflow_session_dir,
            session_info.id.0.as_ref(),
            resume_workflows,
            resume_goal,
        );
        crate::session::resume_status::persist(&session_writer, &snapshot);
    }
    let (workflow_store, workflow_snapshots) =
        crate::session::workflow::store::WorkflowRunStore::from_restored(
            Some(session_writer.clone()),
            persistence.tx.clone(),
            persisted_workflow_runs,
        );
    let workflow_tracker = Arc::new(parking_lot::Mutex::new(
        crate::session::workflow::tracker::WorkflowTracker::from_snapshot(workflow_snapshots),
    ));
    let workflow_notify = crate::session::workflow::notify::WorkflowNotifySender::new(
        session_info.id.clone(),
        gateway.clone(),
        persistence.tx.clone(),
        workflow_store.clone(),
    );
    for state in workflow_tracker.lock().snapshot() {
        workflow_notify.emit(&state, state.elapsed_ms_floor, 0);
    }
    let workflow_manager = Arc::new(tokio::sync::Mutex::new(
        crate::session::workflow::manager::WorkflowManager::new(
            session_info.id.0.to_string(),
            Some(workflow_session_dir),
            session_info.cwd_path(),
            workflow_tracker.clone(),
            workflow_store,
            workflow_notify,
            tool_context.subagent_event_tx.clone().unwrap_or_else(|| {
                tracing::warn!(
                    "workflow manager: no subagent coordinator; agent() spawns will fail"
                );
                tokio::sync::mpsc::unbounded_channel().0
            }),
            Arc::new(|name: &str, fields: &serde_json::Value, replayed: bool| {
                if !replayed {
                    tracing::info!(event = name, %fields, "workflow telemetry");
                }
            }),
            cmd_tx.clone(),
            std::collections::HashMap::new(),
            workflow_max_concurrent_agents,
        ),
    ));
    let (workflow_launch_tx, mut workflow_launch_rx) = tokio::sync::mpsc::unbounded_channel::<
        fuigo_tools::implementations::fuigo_build::workflow::WorkflowLaunchEnvelope,
    >();
    {
        let manager = workflow_manager.clone();
        let launch_cwd = session_info.cwd_path();
        let launch_session_dir = crate::session::persistence::session_dir(&session_info);
        tokio::spawn(async move {
            use crate::session::workflow::registry;
            use fuigo_tools::implementations::fuigo_build::workflow::WorkflowLaunchAck;
            while let Some((req, ack)) = workflow_launch_rx.recv().await {
                if !background_workflows_enabled {
                    let _ = ack.send(WorkflowLaunchAck::Rejected {
                        code: "workflows_disabled",
                        detail: "Background workflows are disabled for this session \
                                 ([workflows] enabled = false / FUIGO_WORKFLOWS=0 / remote flag)."
                            .into(),
                    });
                    continue;
                }
                let input = req.input;
                let origin_prompt_id = req.origin_prompt_id;
                if let Err(detail) = input.validate() {
                    let _ = ack.send(WorkflowLaunchAck::Rejected {
                        code: "workflow_invalid_input",
                        detail,
                    });
                    continue;
                }
                use fuigo_tools::implementations::fuigo_build::workflow::WorkflowSource;
                if let WorkflowSource::Name { name } = &input.source
                    && registry::is_unlisted_builtin(name)
                {
                    let _ = ack.send(WorkflowLaunchAck::Rejected {
                        code: "workflow_user_only",
                        detail: format!("only the user starts '{name}', by typing /{name}"),
                    });
                    continue;
                }
                let registry_snapshot = registry::WorkflowRegistry::scan(Some(&launch_cwd));
                let resolved = match &input.source {
                    WorkflowSource::Name { name } => registry_snapshot.resolve_by_name(name),
                    WorkflowSource::Script { script } => registry::resolve_inline(script.clone()),
                    WorkflowSource::ScriptPath { script_path } => registry::resolve_by_path(
                        std::path::Path::new(script_path),
                        &launch_cwd,
                        Some(&launch_session_dir),
                    ),
                    WorkflowSource::Resume { resume_from_run_id } => {
                        match manager.lock().await.script_copy_for(resume_from_run_id) {
                            Some(script) => registry::resolve_inline(script),
                            None => {
                                let _ = ack.send(WorkflowLaunchAck::Rejected {
                                    code: "workflow_resume_unknown_run",
                                    detail: "no persisted script for that run id".into(),
                                });
                                continue;
                            }
                        }
                    }
                    WorkflowSource::Pause { run_id } => {
                        use fuigo_tools::implementations::fuigo_build::workflow::WorkflowControl;
                        let _ = ack.send(
                            manager
                                .lock()
                                .await
                                .control_ack(run_id, WorkflowControl::Pause),
                        );
                        continue;
                    }
                    WorkflowSource::Stop { run_id } => {
                        use fuigo_tools::implementations::fuigo_build::workflow::WorkflowControl;
                        let _ = ack.send(
                            manager
                                .lock()
                                .await
                                .control_ack(run_id, WorkflowControl::Stop),
                        );
                        continue;
                    }
                };
                let resolved = match resolved {
                    Ok(r) => r,
                    Err(e) => {
                        let code = "workflow_resolve_failed";
                        let _ = ack.send(WorkflowLaunchAck::Rejected {
                            code,
                            detail: e.to_string(),
                        });
                        continue;
                    }
                };
                if input.validate_only {
                    let script = resolved.script.clone();
                    let probe_args = input.args.clone();
                    let agent_budget = input
                        .agent_budget
                        .unwrap_or(fuigo_workflow::DEFAULT_AGENT_BUDGET);
                    tokio::spawn(async move {
                        let verdict = tokio::task::spawn_blocking(move || {
                            fuigo_workflow::validate_script_with_agent_budget(
                                &script,
                                probe_args,
                                agent_budget,
                            )
                        })
                        .await;
                        let msg = match verdict {
                            Ok(Ok(report)) => WorkflowLaunchAck::Validated {
                                name: report.name,
                                phases: report.phases,
                                summary: report.outcome_summary,
                            },
                            Ok(Err(e)) => WorkflowLaunchAck::Rejected {
                                code: "workflow_validation_failed",
                                detail: e.to_string(),
                            },
                            Err(e) => WorkflowLaunchAck::Rejected {
                                code: "workflow_validation_failed",
                                detail: format!("validator panicked: {e}"),
                            },
                        };
                        let _ = ack.send(msg);
                    });
                    continue;
                }
                let definition_name = resolved.meta.name.clone();
                let resume_run_id = match &input.source {
                    WorkflowSource::Resume { resume_from_run_id } => {
                        Some(resume_from_run_id.clone())
                    }
                    _ => None,
                };
                let args = match &resume_run_id {
                    Some(rid) => manager.lock().await.args_copy_for(rid),
                    None => input.args.clone().unwrap_or(serde_json::Value::Null),
                };
                let objective = args
                    .get("objective")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| resolved.meta.description.clone());
                let spec = crate::session::workflow::manager::LaunchSpec {
                    objective,
                    args,
                    agent_budget: input.agent_budget,
                    effort: None,
                    resume_run_id,
                    origin_prompt_id,
                };
                let launch_outcome = {
                    let mut mgr = manager.lock().await;
                    let result = mgr.launch(resolved, spec);
                    let script_path = result
                        .as_ref()
                        .ok()
                        .and_then(|(run_id, _)| mgr.script_copy_path(run_id))
                        .map(|p| p.display().to_string());
                    (result, script_path)
                };
                match launch_outcome {
                    (Ok((run_id, outcome_rx)), script_path) => {
                        let display_name = manager
                            .lock()
                            .await
                            .tracker()
                            .lock()
                            .get(&run_id)
                            .map(|run| run.name.clone())
                            .unwrap_or(definition_name);
                        let _ = ack.send(WorkflowLaunchAck::Started {
                            task_id: run_id.clone(),
                            run_id: run_id.clone(),
                            name: display_name,
                            script_path,
                        });
                        tokio::spawn(async move {
                            if let Ok(outcome) = outcome_rx.await {
                                tracing::info!(run_id, ?outcome, "background workflow finished");
                            }
                        });
                    }
                    (Err(e), _) => {
                        let _ = ack.send(WorkflowLaunchAck::Rejected {
                            code: "workflow_launch_failed",
                            detail: e.to_string(),
                        });
                    }
                }
            }
        });
    }
    let obs_bridge = {
        let sid = fuigo_tool_protocol::SessionId::new(&*session_info.id.0)
            .unwrap_or_else(|_| fuigo_tool_protocol::SessionId::new("unknown").expect("valid"));
        fuigo_computer_hub_sdk::ObservabilityBridge::new(None, sid)
    };
    let mut effective_config = crate::config::load_effective_config()
        .ok()
        .and_then(|raw| crate::agent::config::Config::new_from_toml_cfg(&raw).ok())
        .unwrap_or_default();
    effective_config.remote_settings = remote_settings.clone();
    let goal_classifier_max_runs = effective_config.resolve_goal_classifier_max_runs().value;
    let goal_strategist_every = effective_config
        .resolve_goal_strategist_every(goal_classifier_max_runs)
        .value;
    let goal_reverify_after = effective_config.resolve_goal_reverify_after().value;
    let goal_use_current_model_only = effective_config.resolve_goal_use_current_model_only().value;
    let goal_role_models = {
        let planner = effective_config
            .resolve_goal_planner_model(goal_use_current_model_only)
            .value;
        let strategist = effective_config
            .resolve_goal_strategist_model(goal_use_current_model_only)
            .value;
        let skeptic_pool = effective_config
            .resolve_goal_skeptic_models(goal_use_current_model_only)
            .value
            .into_iter()
            .filter_map(|c| match c {
                crate::agent::config::GoalRoleModelChoice::Explicit(p) => Some(p),
                crate::agent::config::GoalRoleModelChoice::InheritCurrent => None,
            })
            .collect();
        GoalRoleModelConfig {
            planner,
            strategist,
            skeptic_pool,
        }
    };
    let doom_loop_recovery = effective_config.resolve_doom_loop_recovery();
    let resolved_tool_overrides: std::sync::Arc<
        arc_swap::ArcSwapOption<fuigo_sampling_types::ToolOverrides>,
    > = std::sync::Arc::new(arc_swap::ArcSwapOption::empty());
    let title_refresh_enabled = effective_config.title_refresh_gate();
    let initial_title_refresh_idx =
        crate::session::helpers::session_summary::initial_title_refresh_idx(
            title_refresh_watermark,
            title_refresh_enabled != crate::session::post_turn_display::PostTurnGate::Off,
            title_refresh_turns_at_spawn,
        );
    if title_refresh_watermark.is_none() && initial_title_refresh_idx == 0 {
        crate::session::helpers::session_summary::save_title_refresh_watermark(
            Some(&session_writer),
            0,
        );
    }
    let vcs_kind = {
        let root: &std::path::Path = &session_info.cwd_path();
        match fuigo_workspace::session::git::discover_git_root(root) {
            fuigo_workspace::session::git::GitDiscoveryResult::Found(git_root) => {
                fuigo_workspace::session::git::detect_vcs_kind(&git_root)
            }
            _ => fuigo_workspace::session::git::VcsKind::None,
        }
    };
    use crate::session::repo_status_prefix::{
        RepoStatusInputs, RepoStatusPlan, RepoStatusPrefetch, discover_vcs_root,
    };
    let suppress_status_body =
        !crate::util::config::resolve_repo_status_in_system_prompt(remote_settings.as_ref())
            || startup_hints.skip_git_status;
    let starts_fresh = initial_conversation_len == 0;
    let repo_status_plan = if matches!(vcs_kind, fuigo_workspace::session::git::VcsKind::None) {
        RepoStatusPlan::NoRepo
    } else {
        let prefix_cwd = prompt_display_cwd
            .clone()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| session_info.cwd_path());
        if suppress_status_body {
            RepoStatusPlan::RootOnly {
                root: discover_vcs_root(&prefix_cwd),
                vcs_kind,
            }
        } else {
            let inputs = RepoStatusInputs::new(prefix_cwd, vcs_kind);
            let prefetch = starts_fresh
                .then(|| RepoStatusPrefetch::spawn(inputs.clone()))
                .flatten();
            RepoStatusPlan::Gather {
                inputs,
                prefetch: std::cell::RefCell::new(prefetch),
            }
        }
    };
    // `turn_owner_lock` was taken by `spawn_session_on_thread` before this actor exists, so no `turn_started` is
    // ever written unlocked.
    let held_wakes = super::held_wakes::HeldWakes::load(
        &crate::session::persistence::session_dir(&session_info),
        &session_writer,
    )
    .map_err(|e| {
        fuigo_agent::AgentBuildError::InvalidConfig(format!("Could not load held wakes: {e}"))
    })?;
    let mut refusal_prompt = held_wakes.refusal_prompt();
    refusal_prompt.retry_limit_set = retry_limit.is_some();
    // Whoever opens the session decides: any client but our own terminal screen (headless `-p` included) caps stated
    // waits; a subagent follows its parent.
    refusal_prompt.wait_capped = if startup_hints.is_subagent {
        startup_hints
            .parent_session_id
            .as_deref()
            .is_some_and(super::sampler_turn::session_wait_capped)
    } else {
        super::sampler_turn::client_caps_stated_waits(client_type)
    };
    let mut screen = super::screen::Screen::configured(
        &client_caps,
        client_type,
        origin_client.as_ref(),
        &startup_hints,
        &effective_config.toolset,
    );
    let configured = screen.is_some();
    screen = screen.and_then(|s| s.limited_to(agent.definition()));
    if let Some(screen) = &mut screen {
        screen.commands = Some(cmd_tx.downgrade());
    }
    let (detached, hosted) = {
        let control = client_caps.screen.lock();
        (control.detached, control.host_owns_screen == Some(true))
    };
    let screen_off = if hosted {
        Some("the host controls the screen")
    } else if !effective_config.toolset.screen {
        Some("not switched on")
    } else if configured && screen.is_none() {
        Some("not in the allowed tools")
    } else {
        (detached || screen.is_none()).then_some("not Fuigo's own terminal app")
    };
    fuigo_telemetry::unified_log::info(
        "shell.screen.computer_control",
        Some(session_info.id.0.as_ref()),
        Some(serde_json::json!({ "on": screen_off.is_none(), "off_because": screen_off })),
    );
    let ship_guard = tool_context.ship_guard.clone();
    let session = Arc::new_cyclic(|weak: &std::sync::Weak<SessionActor>| SessionActor {
        status_wake: Default::default(),
        me: weak.clone(),
        session_info: session_info.clone(),
        transient_retry_enabled: !startup_hints.is_subagent
            && crate::util::config::resolve_turn_transient_retry(
                remote_settings
                    .as_ref()
                    .and_then(|r| r.turn_transient_retry),
            ),
        transient_retries_prompt_total: std::cell::Cell::new(0),
        // A cold reload recovers the override the session was created with, even when the client does not resend it.
        system_prompt_override: std::cell::RefCell::new(initial_system_prompt_override(
            &session_info,
        )),
        read_dedupe: std::cell::RefCell::new(crate::session::read_dedupe::ReadDedupeCache::new(
            crate::session::read_dedupe::PruneMirror::from(&session_pruning_config),
        )),
        transient_episode_start: std::cell::Cell::new(None),
        auth_method_id,
        model_auth_memo: std::cell::RefCell::new(None),
        attribution_callback,
        auth_manager,
        held_wakes: Arc::new(std::sync::Mutex::new(held_wakes)),
        refusal_prompt: Arc::new(std::sync::Mutex::new(refusal_prompt)),
        is_chat_kind,
        state,
        notifications: NotificationSender {
            gateway: gateway.clone(),
            gateway_enabled: gateway_enabled.clone(),
            persistence_tx: persistence.tx.clone(),
            disk_full: persistence.subscribe_disk_full(),
            client_caps: client_caps.clone(),
        },
        permissions,
        tool_context,
        deny_read_globs,
        mcp_state: mcp_state.clone(),
        mcp_strategy: std::cell::Cell::new(mcp_strategy),
        initial_client_mcp_servers: std::cell::RefCell::new(initial_client_mcp_servers.clone()),
        chat_state_handle,
        unattributed_background_usage: std::sync::atomic::AtomicBool::new(false),
        turn_thought_text_emitted: std::sync::atomic::AtomicBool::new(false),
        unaccepted_output: Default::default(),
        current_prompt_id: current_prompt_id.clone(),
        pending_interactions: pending_interactions.clone(),
        telemetry_enabled,
        supports_backend_search: std::cell::Cell::new(sampling_config.supports_backend_search),
        programmatic_tool_calling: std::cell::Cell::new(sampling_config.programmatic_tool_calling),
        tool_overrides: std::cell::RefCell::new(None),
        resolved_tool_overrides: resolved_tool_overrides.clone(),
        compactions_remaining: std::cell::Cell::new(sampling_config.compactions_remaining),
        compaction_at_tokens: std::cell::Cell::new(sampling_config.compaction_at_tokens),
        doom_loop_recovery,
        doom_loop_turn_tally: Default::default(),
        file_state_tracker,
        rewind_pending_prompt: std::sync::Mutex::new(None),
        delivery_tools: std::cell::RefCell::new(startup_hints.delivery_tools.clone()),
        attach_non_interactive: std::rc::Rc::new(std::cell::Cell::new(
            startup_hints.non_interactive,
        )),
        commands_on_client,
        startup_hints,
        permission_mode_order: tokio::sync::Mutex::new(()),
        forked_tool_override,
        compaction: super::compaction_config::CompactionConfig {
            threshold_percent: std::cell::Cell::new(auto_compact_threshold_percent),
            threshold_source: std::cell::RefCell::new(auto_compact_threshold),
            force_compact: force_compact.clone(),
            context_window_override,
            context_window_selection: context_window_selection.clone(),
            count: std::sync::atomic::AtomicU64::new(0),
            density: Default::default(),
            flux_cap: Default::default(),
            cut_notice: Default::default(),
            idle: Default::default(),
            auto_compact_suppressed: std::sync::atomic::AtomicU8::new(if hook_agent {
                super::compaction_config::SUPPRESS_ALWAYS
            } else {
                super::compaction_config::SUPPRESS_NONE
            }),
            overflow_compactions_since_response: std::cell::Cell::new(0),
            ineffective: Default::default(),
            size_floor: Default::default(),
            size_refused: Default::default(),
            left_out: Default::default(),
            previous_model: std::cell::Cell::new(None),
            compaction_mode,
            verbatim_input: compaction_verbatim_input,
            tool_choice: compaction_tool_choice,
            prefire: crate::session::compaction_config::PrefireState::default(),
            prefix_released: std::sync::atomic::AtomicBool::new(false),
            cancel: Default::default(),
        },
        memory: super::memory_state::SessionMemory {
            suspended_storage: std::cell::RefCell::new(None),
            flush_config: memory_config.as_ref().map_or_else(
                || crate::config::MemoryFlushConfig {
                    enabled: false,
                    ..Default::default()
                },
                |mc| mc.flush.clone(),
            ),
            is_flushing: std::sync::atomic::AtomicBool::new(false),
            last_flush_compaction: std::sync::atomic::AtomicU64::new(0),
            storage: std::cell::RefCell::new(memory_storage_for_session),
            save_on_end: memory_config
                .as_ref()
                .is_none_or(|mc| mc.session.save_on_end),
            backend_params: memory_backend_params_for_session,
            initial_injection_config: memory_initial_injection_config,
            context_injected: std::sync::atomic::AtomicBool::new(false),
            flush_count: std::sync::atomic::AtomicU64::new(0),
            last_flush_content: std::cell::RefCell::new(None),
            flush_success_count: std::sync::atomic::AtomicU64::new(0),
            flush_error_count: std::sync::atomic::AtomicU64::new(0),
            search_counter: std::cell::RefCell::new(memory_search_counter),
            injection_count: std::sync::atomic::AtomicU64::new(0),
            compaction_recovery_count: std::sync::atomic::AtomicU64::new(0),
            chunks_added: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dream_config: memory_config
                .as_ref()
                .map_or_else(Default::default, |mc| mc.dream),
            dream_count: std::sync::atomic::AtomicU64::new(0),
            dream_success_count: std::sync::atomic::AtomicU64::new(0),
            dream_error_count: std::sync::atomic::AtomicU64::new(0),
        },
        session_start: std::time::Instant::now(),
        inference_idle_timeout: Duration::from_secs(inference_idle_timeout_secs),
        uncharged_401_park_enabled: crate::util::config::resolve_uncharged_401_park(
            remote_settings.as_ref().and_then(|r| r.uncharged_401_park),
        ),
        max_turns,
        max_retries: resolved_max_retries,
        rate_limit_waits: RateLimitWaitConfig::with_max_attempts(subagent_rate_limit_max_attempts),
        pending_interjections: InterjectionBuffer::new(),
        pending_skill_reminders: Mutex::new(Vec::new()),
        idle_flush_timeout: memory_config
            .as_ref()
            .and_then(|mc| mc.flush.idle_timeout_secs)
            .map(std::time::Duration::from_secs),
        dream_check_timeout: memory_config
            .as_ref()
            .filter(|mc| mc.dream.enabled || mc.dream.pager_auto_default)
            .and_then(|mc| mc.dream.check_interval_secs)
            .filter(|&s| s > 0)
            .map(std::time::Duration::from_secs),
        last_idle_flush_conversation_len: std::sync::atomic::AtomicUsize::new(
            initial_conversation_len,
        ),
        event_tx,
        buffering_settings,
        client_identifier: session_client_identifier.clone(),
        origin_client: origin_client.clone(),
        feedback_manager: feedback_manager.clone(),
        upload_queue: upload_queue.clone(),
        sync_loop_cancel: sync_loop_cancel.clone(),
        agent: std::cell::RefCell::new(agent),
        last_reported_branch: Arc::new(Mutex::new(None)),
        git_head_enabled: fs_watch_caps.git_head,
        status_line_enabled: client_caps.status_line.clone(),
        models_manager,
        display_cwd: {
            let lock = std::sync::OnceLock::new();
            if let Some(ref cwd) = prompt_display_cwd {
                let _ = lock.set(cwd.clone());
            }
            lock
        },
        active_agent_type: parking_lot::Mutex::new(initial_agent_type),
        queue_exit_reminder_on_approved_exit,
        active_skill: parking_lot::Mutex::new(None),
        ship_guard,
        admin_policy_watch: Default::default(),
        current_prompt_mode: current_prompt_mode.clone(),
        turn_start_prompt_mode: parking_lot::Mutex::new(restored_prompt_mode),
        turn_prompt_mode: turn_prompt_mode.clone(),
        plan_mode: plan_mode.clone(),
        goal_enabled,
        background_workflows_enabled,
        goal_harness_enabled: std::sync::atomic::AtomicBool::new(if background_workflows_enabled {
            goal_enabled
        } else {
            false
        }),
        goal_harness_availability_reconciled: std::sync::atomic::AtomicBool::new(false),
        goal_tracker,
        goal_turn_task_ids: parking_lot::Mutex::new(std::collections::HashSet::new()),
        goal_continuation_streak: std::sync::atomic::AtomicU32::new(0),
        goal_blocked_streak: std::sync::atomic::AtomicU32::new(0),
        goal_update_rx: std::cell::RefCell::new(Some(goal_update_rx)),
        goal_update_tx,
        workflow_manager: workflow_manager.clone(),
        workflow_launch_tx: workflow_launch_tx.clone(),
        goal_classifier_enabled: effective_config
            .resolve_goal_classifier_enabled(goal_enabled)
            .value,
        goal_planner_enabled: effective_config
            .resolve_goal_planner_enabled(goal_enabled)
            .value,
        goal_summary_enabled: effective_config
            .resolve_goal_summary_enabled(goal_enabled)
            .value,
        goal_verifier_skeptic_count: effective_config.resolve_goal_verifier_count().value,
        goal_role_models,
        goal_use_current_model_only,
        goal_classifier_max_runs,
        goal_strategist_every,
        goal_reverify_after,
        goal_plan_reconciled: std::sync::atomic::AtomicBool::new(false),
        pending_classifier_completions: parking_lot::Mutex::new(VecDeque::new()),
        goal_classifier_in_flight: std::sync::atomic::AtomicBool::new(false),
        managed_mcp_handle,
        tool_metadata_snapshot: Arc::new(std::sync::Mutex::new(
            crate::session::tool_index::ToolMetadataSnapshot {
                native_presentation: initial_native_presentation,
                ..Default::default()
            },
        )),
        peer_admission: {
            let admission = crate::session::peer_admission::PeerAdmissionState::for_session(
                &session_info.id.to_string(),
            );
            if guard_kept_feature_off {
                admission.note_guard_kept_feature_off();
            }
            // S6.6: a stored integrity hold is up again before the actor can decide any message.
            if integrity_hold_from_history {
                admission.integrity_restore_tripped();
            }
            // S7: before the actor can decide any tool request or send any message. The denial log is the session tree's (shared
            // with subagents, which restore nothing).
            peer_stored_state.apply(
                &peer_denial_log,
                &admission,
                crate::session::peer_admission::now_secs(),
                fuigo_workspace::permission::mono_secs(),
            );
            admission
        },
        mcp_announcements: Mutex::new(
            persisted_announcement_state
                .map(crate::session::announcement_state::McpAnnounced::from_persisted)
                .unwrap_or_default(),
        ),
        mcp_reminder_mode: McpReminderMode::from_env(),
        mcp_reminder_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        mcp_connecting_reminder_injected: std::cell::Cell::new(false),
        mcp_handshakes_done: Arc::new(tokio::sync::Notify::new()),
        user_input_generation: std::sync::atomic::AtomicU64::new(0),
        laziness_debug_log: laziness_debug_log.map(|p| std::sync::Arc::from(p.as_path())),
        last_live_orphan_reconcile: std::cell::Cell::new(None),
        deferred_prefix: TaskSlot::new(),
        instructions_built_trusted: std::cell::Cell::new(instructions_built_trusted),
        withheld_pending: std::cell::Cell::new(withheld_pending),
        head_holder_owed: std::cell::Cell::new(head_holder_owed),
        trust_reply_wait_armed: std::cell::Cell::new(withheld_pending),
        start_reserved: std::rc::Rc::new(std::cell::Cell::new(false)),
        plan_restore_holds: std::cell::Cell::new(0),
        owns_permission_manager,
        repo_status_prefetch: crate::session::repo_status_prefix::RepoStatusPrefetchState::new(
            repo_status_plan,
        ),
        extension_registry: session_extension_registry(weak.clone()),
        last_announced_local_date: std::cell::Cell::new(chrono::Local::now().date_naive()),
        prefix_carries_fallback_date: std::cell::Cell::new(initial_prefix_carries_fallback_date),
        last_search_prompt_index: std::sync::atomic::AtomicI64::new(-1),
        last_api_request_at: std::sync::atomic::AtomicI64::new(0),
        hook_watch: Default::default(),
        hook_registry: std::cell::RefCell::new(built_hook_registry),
        hook_registry_live: hook_registry_for_handle.clone(),
        turn_report: Default::default(),
        session_start_context: Default::default(),
        turn_abort: Default::default(),
        turn_end_tx: Default::default(),
        client_hooks: std::cell::RefCell::new(client_hooks),
        hook_resolved_workspace_root: resolved_workspace_root,
        vcs_kind,
        hook_load_errors: std::cell::RefCell::new(_hook_load_errors),
        plugin_registry: std::cell::RefCell::new(plugin_registry.clone()),
        plugin_registry_live: plugin_registry_for_handle.clone(),
        mcp_merge: crate::session::acp_session::McpMergeState {
            plugins_trusted: std::cell::Cell::new(plugins_trusted),
            hooks_trusted: std::cell::Cell::new(hooks_trusted),
            ..Default::default()
        },
        scheduler_handle_live: scheduler_handle_for_handle.clone(),
        plugin_registry_handle,
        events: crate::session::events::EventTracker::new(&session_writer),
        _turn_owner_lock: turn_owner_lock,
        observability_bridge: obs_bridge,
        current_turn_number: std::cell::Cell::new(0),
        last_recap_main_turn: std::cell::Cell::new(initial_last_recap_main_turn),
        recap_in_flight: std::cell::Cell::new(false),
        recap_epoch: std::cell::Cell::new(0),
        turn_summary_task: std::cell::RefCell::new(None),
        turn_summary_generation: std::cell::Cell::new(0),
        turn_summary_origin: Default::default(),
        turn_summary_enabled: effective_config.turn_summary_gate(),
        title_refresh_enabled,
        last_sent_tool_specs: std::cell::RefCell::new(None),
        screen,
        code_mode: super::code_mode::CodeMode::new(
            weak.clone(),
            code_mode_enabled,
            code_mode_retained,
            &code_mode_bridge,
        ),
        last_switch_auto: std::cell::Cell::new(false),
        title_refresh_task: std::cell::RefCell::new(None),
        title_refresh_generation: std::cell::Cell::new(0),
        next_title_refresh_idx: std::cell::Cell::new(initial_title_refresh_idx),
        session_turn_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        streaming_turn_capture: parking_lot::Mutex::new(StreamingTurnCapture::default()),
        turn_stream_drained: parking_lot::Mutex::new(std::collections::HashMap::new()),
        pending_image_strip: parking_lot::Mutex::new(std::collections::HashMap::new()),
        image_strip_rewrite_barrier: ImageStripRewriteBarrier::new(),
        sampler_handle,
        sampling_gate,
        rebuild_spec: rebuild_spec.clone(),
        image_description_model,
        image_describe_cache: Arc::new(crate::session::image_describe::ImageDescribeCache::new()),
        subagent_token_records: parking_lot::Mutex::new(HashMap::new()),
        workspace_ops: workspace_ops.clone(),
        trace_config_template: std::cell::RefCell::new(None),
    });
    if owns_permission_manager {
        session.wire_permission_prompt_notification();
    }
    super::hook_dispatch::register_model_hook_session(&session);
    super::sampler_turn::bind_refusal_prompt(
        &session.session_info.id.to_string(),
        &session.refusal_prompt,
    );
    if goal_was_restored {
        session.refresh_goal_spend().await;
        let current_tokens = session.chat_state_handle.get_total_tokens().await as i64;
        let (tokens_used, finished_marginal) = session.goal_tokens(current_tokens);
        session.goal_notify_sender().emit_goal_updated(
            &mut session.goal_tracker.lock(),
            tokens_used,
            finished_marginal,
        );
    }
    session.emit_resolved_tool_overrides();
    {
        let drainer_session = session.clone();
        let mut sampler_event_rx = sampler_event_rx;
        tokio::task::spawn_local(async move {
            while let Some(event) = sampler_event_rx.recv().await {
                drainer_session.handle_sampling_event(event).await;
            }
            tracing::debug!("sampler event drainer exiting (channel closed)");
        });
    }
    if !background_workflows_enabled {
        let drainer_session = session.clone();
        let Some(mut goal_update_rx) = session.goal_update_rx.borrow_mut().take() else {
            unreachable!("goal_update_rx must be Some at session spawn");
        };
        tokio::task::spawn_local(async move {
            while let Some(envelope) = goal_update_rx.recv().await {
                let current_tokens =
                    drainer_session.chat_state_handle.get_total_tokens().await as i64;
                drainer_session
                    .drain_goal_updates_with_extra(
                        current_tokens,
                        DrainPurpose::MidTurn,
                        vec![envelope],
                    )
                    .await;
            }
            tracing::debug!("goal update drainer exiting (channel closed)");
        });
    }
    {
        let snapshot = session.tool_metadata_snapshot.clone();
        let tool_index = crate::session::tool_index::Bm25ToolSearchIndex::new(snapshot);
        session
            .tool_bridge_handle()
            .update_resource(fuigo_tools::types::tool_index::ToolIndex(
                std::sync::Arc::new(tool_index),
            ))
            .await;
    }
    if let Some(client) = managed_gateway_tool_client.clone() {
        session.tool_bridge_handle().update_resource(client).await;
    }
    if session.code_mode.available() {
        // Shell tools that do not stamp an owner by default read this, so Stop and Send Now can settle their commands.
        session
            .tool_bridge_handle()
            .update_resource(fuigo_tools::types::resources::CodeModeOn)
            .await;
    }
    {
        let plan_path = session.plan_mode.lock().plan_file_path().to_path_buf();
        session
            .tool_bridge_handle()
            .update_resource(fuigo_tools::types::resources::PlanFilePath(plan_path))
            .await;
    }
    session.inject_deny_read_globs().await;
    if session.permissions.is_auto_mode() {
        session.wire_permission_auto_llm_classifier().await;
    }
    // S6.6: a restored peer-influenced session is watched from the start, not after its first tool batch.
    session.arm_peer_integrity();
    session
        .tool_bridge_handle()
        .update_resource(
            fuigo_tools::implementations::fuigo_build::workflow::WorkflowLaunchHandle(
                session.workflow_launch_tx.clone(),
            ),
        )
        .await;
    if !background_workflows_enabled {
        session
            .tool_bridge_handle()
            .update_resource(
                fuigo_tools::implementations::fuigo_build::update_goal::GoalUpdateHandle(
                    session.goal_update_tx.clone(),
                ),
            )
            .await;
    }
    session.peer_admission.set_admin_tx(&cmd_tx);
    // A subagent is not offered the peer tools (builder), so it gets no host handle either.
    if crate::session::peer_message::peer_messaging_enabled() && !session.startup_hints.is_subagent
    {
        session
            .tool_bridge_handle()
            .update_resource(fuigo_peer::host::PeerHostHandle(session.peer_host()))
            .await;
        {
            session
                .tool_bridge_handle()
                .update_resource(session.spawn_peer_refuse_pump())
                .await;
            // Default inbound (DESIGN line 290): an interactive (TUI) host opts its main sessions in; ACP and headless stay out.
            if let Some(config) =
                crate::peer_inbox::driver::default_admission(session.startup_hints.is_subagent)
            {
                if crate::peer_inbox::driver::direct_pager() {
                    session.peer_admission.gate().set_interactive();
                }
                session.peer_admission.configure(config);
            }
        }
    }
    if let Some(ref display_cwd) = prompt_display_cwd {
        session
            .tool_bridge_handle()
            .set_display_cwd(std::path::PathBuf::from(display_cwd))
            .await;
    }
    if let Some(storage) = session.memory.storage() {
        crate::session::memory::init_sqlite_vec();
        let index_config = memory_config
            .as_ref()
            .map_or_else(Default::default, |mc| mc.index.clone());
        let embed_config = memory_config
            .as_ref()
            .map(|mc| mc.embedding.clone())
            .unwrap_or_default();
        let embed_dims = embed_config.dimensions;
        let sampling_base_url = embed_base_url.clone();
        let sampling_api_key = embed_api_key.clone();
        let session_id_for_reindex = session_info.id.to_string();
        let chunks_added_counter = session.memory.chunks_added.clone();
        tokio::task::spawn_local(async move {
            let db_path = storage.workspace_dir().join("index.sqlite");
            if let Ok(mut index) = crate::session::memory::MemoryIndex::open_or_create(
                &db_path,
                storage.clone(),
                index_config,
                embed_dims,
            ) && let Ok(files) = storage.list_memory_files()
            {
                let reindex_start = std::time::Instant::now();
                let (mut total_added, mut total_updated, mut total_removed) = (0, 0, 0);
                for file in &files {
                    let source = storage.classify_source(file);
                    if let Ok(stats) = index.reindex_file(file, source) {
                        total_added += stats.added;
                        total_updated += stats.updated;
                        total_removed += stats.removed;
                    }
                }
                tracing::info!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    files = files.len(),
                    "MEMORY_REINDEX: background reindex complete"
                );
                let embedded_count = if let Some(api_key) = sampling_api_key {
                    if let Some(provider) =
                        crate::session::memory::embedding::ApiEmbeddingProvider::from_session(
                            &embed_config,
                            sampling_base_url,
                            api_key,
                        )
                    {
                        crate::session::memory::embed_missing_chunks(&mut index, &provider).await
                    } else {
                        0
                    }
                } else {
                    0
                };
                fuigo_telemetry::session_ctx::log_event(
                    fuigo_telemetry::memory_telemetry::MemoryReindex {
                        session_id: session_id_for_reindex.clone(),
                        source: "init".to_owned(),
                        added: total_added,
                        updated: total_updated,
                        removed: total_removed,
                        embedded: embedded_count,
                        duration_ms: reindex_start.elapsed().as_millis() as u64,
                        trigger: "init".to_owned(),
                    },
                );
                chunks_added_counter
                    .fetch_add(total_added as u64, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }
    if let Some(cancel) = sync_loop_cancel {
        tracing::info!(
            session_id = %session_info.id.0,
            "Spawning feedback sync loop"
        );
        let fm = feedback_manager.clone();
        tokio::spawn(async move {
            fm.run_sync_loop(cancel).await;
        });
    } else {
        tracing::debug!(
            session_id = %session_info.id.0,
            "No feedback client available, skipping sync loop"
        );
    }
    {
        use agent_client_protocol::Client as _;
        use fuigo_tools::implementations::fuigo_build::ask_user_question::{
            AskUserQuestionExtRequest, AskUserQuestionExtResponse, UserQuestionError,
            UserQuestionResponse,
        };
        let gateway = session.notifications.gateway.clone();
        let session_id = session.session_info.id.clone();
        let current_prompt_mode = session.current_prompt_mode.clone();
        let pending_interactions = session.pending_interactions.clone();
        let session_for_hooks = session.clone();
        let question_scopes = session.tool_context.prompt_scope.clone();
        let mut user_question_rx = user_question_rx;
        tokio::task::spawn_local(async move {
            while let Some(mut request) = user_question_rx.recv().await {
                // Prompt scope (1.0.48): this loop runs on its own task; the question belongs to the tool call that asked.
                let question_scope = question_scopes
                    .scope_of(&crate::session::prompt_scope::tool_call_work_id(
                        &request.tool_call_id,
                    ))
                    .unwrap_or_default();
                question_scope.scope(async {
                use fuigo_tools::implementations::fuigo_build::ask_user_question::AskUserQuestionMode;
                let mode = match *current_prompt_mode.lock() {
                    PromptMode::Plan => AskUserQuestionMode::Plan,
                    _ => AskUserQuestionMode::Default,
                };
                let ext_req = AskUserQuestionExtRequest {
                    session_id: session_id.0.to_string(),
                    tool_call_id: request.tool_call_id.clone(),
                    questions: request.questions.clone(),
                    mode,
                };
                debug_assert!(
                    !ext_req.session_id.is_empty(),
                    "ask_user_question reverse-request must carry a non-empty sessionId (design §5.4)"
                );
                let ext_request = agent_client_protocol::ExtRequest::new(
                    "fuigo/ask_user_question",
                    serde_json::value::to_raw_value(&ext_req)
                        .expect("AskUserQuestionExtRequest serialization should not fail")
                        .into(),
                );
                session_for_hooks
                    .dispatch_notification_hook(
                        "elicitation_dialog",
                        Some("User question requested".into()),
                        None,
                        Some("info".into()),
                    )
                    .await;
                let questions_for_response = request.questions.clone();
                let tool_call_id = request.tool_call_id.clone();
                let result = {
                    let _pending_guard =
                        crate::session::pending_interaction::PendingInteractionGuard::new(
                            pending_interactions.clone(),
                            gateway.clone(),
                            session_id.clone(),
                            tool_call_id.clone(),
                            crate::session::pending_interaction::PendingKind::Question,
                            questions_for_response.first().map(|q| q.question.clone()),
                        );
                    tokio::select! {
                        biased;
                        () = request.result_tx.closed() => {
                            tracing::info!(
                                %tool_call_id,
                                "ask_user_question tool receiver closed (timeout or cancel); abandoning ACP wait"
                            );
                            Ok(UserQuestionResponse::Cancelled)
                        }
                        acp_result = gateway.ext_method(ext_request) => {
                            match acp_result {
                                Ok(raw) => {
                                    match serde_json::from_str::<AskUserQuestionExtResponse>(
                                        raw.0.get(),
                                    ) {
                                        Ok(typed) => {
                                            Ok(typed.into_response(questions_for_response))
                                        }
                                        Err(e) => Err(UserQuestionError::MalformedResponse(
                                            e.to_string(),
                                        )),
                                    }
                                }
                                Err(e) => Err(UserQuestionError::TransportError(crate::sampling::error::acp_error_text(&e))),
                            }
                        }
                    }
                };
                let _ = request.result_tx.send(result);
                            }).await;
            }
        });
    }
    let (session_done_tx, session_done_rx) = tokio::sync::oneshot::channel::<()>();
    let spawn_snapshot = crate::session::SpawnSnapshot {
        applied_tool_overrides: session.effective_tool_overrides(),
    };
    let telemetry_ctx = fuigo_telemetry::session_ctx::TelemetryCtx::new(
        session.session_info.id.0.to_string(),
        session.tool_context.prompt_index.clone(),
    );
    if let Some(metrics) = harness_metrics {
        let hooks: Vec<super::telemetry::HookRegInfo> = session
            .hook_registry
            .borrow()
            .as_ref()
            .map(|reg| {
                reg.all_hooks()
                    .iter()
                    .map(|s| super::telemetry::HookRegInfo::from_spec(s))
                    .collect()
            })
            .unwrap_or_default();
        let telemetry_enabled = session.telemetry_enabled;
        tokio::spawn(async move {
            let ev = metrics.into_event(hooks).await;
            fuigo_telemetry::session_ctx::log_event_dual(telemetry_enabled, ev);
        });
    }
    let hosting = fuigo_telemetry::activity::SESSIONS_ACTIVE.enter();
    let peer_gate = session.peer_admission.gate();
    let release_tx = persistence.tx.clone();
    tokio::task::spawn_local(async move {
        let _hosting = hosting;
        fuigo_telemetry::session_ctx::with_session_ctx(
            telemetry_ctx,
            run_session(
                session,
                cmd_rx,
                chat_state_event_rx,
                event_rx,
                fs_notify_config,
                codebase_indexes,
                index_root_for_session,
                fs_watch_caps,
            ),
        )
        .await;
        // F5-C5 (design F5 §6.1): the session ended; its tail writes are queued, so the persistence task writes them,
        // drops its writer clone and ends, even while other handles to it are still held.
        let _ = release_tx.send(crate::session::persistence::PersistenceMsg::ReleaseWriter);
        let _ = session_done_tx.send(());
    });
    Ok((
        SessionHandle {
            cmd_tx,
            peer_gate,
            persistence_tx: persistence.tx.clone(),
            current_prompt_id,
            pending_interactions,
            info: session_info,
            max_turns,
            resolved_tool_overrides,
            hunk_tracker_handle,
            chat_state_handle: chat_state_handle_for_handle,
            signals_handle,
            gateway_enabled,
            status_line_enabled: client_caps.status_line.clone(),
            client_caps,
            mcp_servers: admitted_mcp_servers,
            initial_client_mcp_servers,
            display_cwd: None,
            feedback_manager: feedback_manager.clone(),
            upload_queue: upload_queue.clone(),
            upload_failures_since_success: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            tool_context: tool_context_for_handle,
            model_id: session_model_id,
            spawn_snapshot,
            scheduler_background_loops,
            reasoning_effort: sampling_config.reasoning_effort,
            context_window_selection,
            yolo_mode: session_yolo_mode,
            origin_client: origin_client.clone(),
            code_nav_enabled,
            ask_user_question_enabled,
            non_interactive: session_non_interactive,
            plan_mode: plan_mode.clone(),
            current_prompt_mode: current_prompt_mode.clone(),
            force_compact,
            permission_handle: permissions_for_handle,
            attribution_callback: attribution_callback_for_handle,
            agent_name: agent_name_for_handle,
            agent_tools,
            restricted_profile,
            managed_mcp_proxy_base_url,
            session_default_agent_profile,
            allowed_subagent_types: allowed_subagent_types_for_handle,
            hook_registry: hook_registry_for_handle,
            plugin_registry: plugin_registry_for_handle,
            workspace_ops: workspace_ops_for_handle,
            terminal_backend: Some(terminal_backend.clone()),
            tools_notification_handle: Some(tools_notification_handle.clone()),
            scheduler_handle: scheduler_handle_for_handle,
        },
        permission_events_rx,
        system_prompt,
        session_done_rx,
    ))
}
/// Handle for a session's dedicated thread.
/// Stored separately from `SessionHandle` (which derives `Clone`) because `JoinHandle` is not `Clone`.
pub struct SessionThread {
    join_handle: std::thread::JoinHandle<()>,
}
impl SessionThread {
    /// Check if the session thread has exited (panicked or finished).
    pub fn is_finished(&self) -> bool {
        self.join_handle.is_finished()
    }
    /// Construct from a raw `JoinHandle`. Used in tests.
    #[cfg(test)]
    pub fn from_handle(handle: std::thread::JoinHandle<()>) -> Self {
        Self {
            join_handle: handle,
        }
    }
}
/// Return type from the session thread's initialization, sent via oneshot.
struct SessionInitResult {
    handle: SessionHandle,
    permission_events_rx: mpsc::UnboundedReceiver<PermissionEvent>,
    system_prompt: String,
}
/// Spawn a session actor on a dedicated thread with its own tokio runtime and `LocalSet`.
///
/// The entire `spawn_session_actor` body runs on the session thread.
/// The `!Send` `SessionActor` is constructed there and never crosses a thread boundary.
/// The `Send` construction parameters are moved into the thread.
/// The `Send` results (`SessionHandle`, `permission_events_rx`, `system_prompt`) are sent back to the caller via a oneshot channel.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn spawn_session_on_thread(
    session_info: SessionInfo,
    gateway: GatewaySender,
    sampling_config: SamplingConfig,
    credentials: fuigo_chat_state::Credentials,
    auth_method_id: crate::agent::auth_method::SharedAuthMethodId,
    auth_manager: Option<Arc<AuthManager>>,
    attribution_callback: Option<fuigo_sampler::SharedAttributionCallback>,
    tool_context: ToolContext,
    mcp_servers: Vec<acp::McpServer>,
    initial_client_mcp_servers: crate::session::managed_mcp::ClientMcpSeed,
    mcp_meta_config_map: McpMetaConfigMap,
    parent_mcp_pool: Option<crate::session::mcp_servers::SharedMcpPool>,
    acp_mcp_servers: Vec<crate::session::mcp_servers::AcpServerEntry>,
    support_permission: bool,
    telemetry_enabled: bool,
    auto_update: Option<bool>,
    persistence: PersistenceHandle,
    conversation: Vec<ConversationItem>,
    rewind_points_path: Option<std::path::PathBuf>,
    fs_notify_config: Option<ClientFsConfig>,
    initial_total_tokens: u64,
    startup_hints: StartupHints,
    client_type: ClientType,
    auto_compact_threshold: crate::session::AutoCompactThreshold,
    system_prompt_label: String,
    compaction_mode: fuigo_chat_state::CompactionMode,
    compaction_verbatim_input: bool,
    compaction_tool_choice: crate::util::config::CompactionToolChoice,
    two_pass_enabled: bool,
    buffering_settings: Option<BufferingSettings>,
    origin_client: Option<crate::http::OriginClientInfo>,
    codebase_indexes: std::sync::Arc<parking_lot::Mutex<CodebaseIndexManager>>,
    code_nav_enabled: bool,
    fs_watch_caps: fs_watch::FsWatchCapabilities,
    client_caps: crate::session::notifications::SessionClientCaps,
    feedback_proxy_url: Option<String>,
    feedback_user_token: Option<String>,
    feedback_alpha_test_key: Option<String>,
    deployment_key: Option<String>,
    client_terminal_capable: bool,
    client_fs_capable: bool,
    gateway_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    agent_definition: AgentDefinition,
    session_default_agent_profile: Option<String>,
    skills_config: SkillsConfig,
    preloaded_skills: Option<Vec<fuigo_tools::implementations::skills::types::SkillInfo>>,
    compat: CompatConfig,
    incremental_bash_output: bool,
    persisted_signals: Option<crate::session::signals::SessionSignals>,
    persisted_plan_mode: Option<crate::session::plan_mode::PlanModeSnapshot>,
    persisted_goal_mode: Option<crate::session::goal_tracker::GoalOrchestration>,
    persisted_workflow_runs: Vec<crate::session::workflow::store::RestoredWorkflowRun>,
    persisted_announcement_state: Option<crate::session::announcement_state::AnnouncementState>,
    memory_config: Option<crate::config::MemoryConfig>,
    loc_tracking_enabled: bool,
    feedback_flags: crate::session::feedback_manager::FeedbackFlags,
    managed_mcp_handle: crate::session::managed_mcp::ManagedMcpStateHandle,
    managed_mcp_proxy_base_url: String,
    session_model_id: acp::ModelId,
    session_yolo_mode: bool,
    session_auto_mode: bool,
    session_client_identifier: Option<String>,
    inference_idle_timeout_secs: u64,
    max_retries: Option<u32>,
    subagent_rate_limit_max_attempts: u32,
    web_search_sampling_config: Option<fuigo_sampler::SamplerConfig>,
    web_fetch_config: fuigo_tools::implementations::fuigo_build::web_fetch::WebFetchConfig,
    image_gen_config: fuigo_tools::implementations::fuigo_build::image_gen::ImageGenConfig,
    video_gen_config: fuigo_tools::implementations::fuigo_build::video_gen::VideoGenConfig,
    app_builder_deployer_config: fuigo_tools::implementations::fuigo_build::app_builder::AppBuilderDeployerConfig,
    write_file_enabled: bool,
    active_agent_messages_enabled: bool,
    subagent_model_inheritance: bool,
    goal_enabled: bool,
    background_workflows_enabled: bool,
    subagents_enabled: bool,
    subagents_max_depth: u32,
    workflow_max_concurrent_agents: usize,
    media_gen_batch_limits: fuigo_tools::media_gen_limits::MediaGenBatchLimits,
    ask_user_question_enabled: bool,
    client_hooks: crate::extensions::hooks::ClientHooks,
    prompt_display_cwd: Option<String>,
    subagent_toggle: std::collections::HashMap<String, bool>,
    persona_summaries: Vec<String>,
    prompt_audience: fuigo_agent::prompt::context::PromptAudience,
    role_instructions: Option<String>,
    persona_instructions: Option<String>,
    disable_web_search: bool,
    backend_tools_enabled: bool,
    respect_gitignore: bool,
    path_not_found_hints: bool,
    tool_params_json: crate::session::agent_rebuild::ResolvedToolParamsJson,
    plugin_registry: Option<std::sync::Arc<fuigo_agent::plugins::PluginRegistry>>,
    plugin_registry_handle: Option<fuigo_agent::plugins::SharedPluginRegistryHandle>,
    models_manager: crate::agent::models::ModelsManager,
    parent_traceparent: Option<String>,
    inherited_permission_handle: Option<fuigo_workspace::permission::PermissionHandle>,
    api_key_provider: Option<fuigo_tools::types::SharedApiKeyProvider>,
    image_description_model: String,
    // The override registry and the notes its build produced (disk and plugin hooks), so `/hooks` shows them
    hook_registry_override: Option<(
        std::sync::Arc<fuigo_hooks::discovery::HookRegistry>,
        Vec<fuigo_hooks::error::HookError>,
    )>,
    workspace_ops: fuigo_workspace::WorkspaceOps,
    cli_permission_rules: Vec<fuigo_workspace::permission::types::PermissionRule>,
    launch_policy: Option<Arc<fuigo_workspace::permission::launch_policy::LaunchPolicy>>,
    todo_gate: bool,
    remote_settings: Option<crate::util::config::RemoteSettings>,
    laziness_debug_log: Option<std::path::PathBuf>,
    parent_terminal_backend: Option<
        std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>,
    >,
    parent_scheduler_handle: Option<
        fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle,
    >,
    max_turns: Option<usize>,
    forked_tool_override: Option<Vec<ToolSpec>>,
    is_chat_kind: bool,
    spawn_ctx: Option<fuigo_telemetry::subagent_spawn::SpawnPhaseContext>,
    sampling_gate: Option<Arc<tokio::sync::Semaphore>>,
    session_writer: fuigo_session_writer::SessionWriter,
) -> Result<
    (
        SessionHandle,
        mpsc::UnboundedReceiver<PermissionEvent>,
        String,
        SessionThread,
    ),
    acp::Error,
> {
    // The session's turn-owner lock, taken before the thread and the actor exist: no `turn_started` is ever written
    // unlocked, and a load dropped during the wait leaves nothing behind. The wait is async (this runs on the agent's
    // `LocalSet`) and bounded; a recovery elsewhere that holds the session past the bound fails the load with a retry
    // message instead of waiting forever, and no actor is started.
    // 1.0.30 P30-DIRECT: the actor holds the session's writer lock for its whole life (moved into its thread below), so
    // no other process opens the session while this one can write it. Re-entrant within this process.
    let writer_lock = crate::session::session_writer_lock::acquire(
        &crate::session::persistence::session_dir(&session_info),
    )
    .await
    .map_err(crate::session::session_writer_lock::HeldElsewhere::into_acp_error)?;
    // The session's writer (design F5 §5.4.2, §5.5): claimed by the caller with the waiting claim before this runs
    // (`session/new` at the start of setup, chat kind included; a cold load after admission and before its first read;
    // a subagent child before its bootstrap), and moved in here. Its clones live in the actor (the rebuild spec, the
    // event log, the resume manifest) and the toolset, and end with the session's thread. Every session folder this
    // spawns therefore has a writer; there is no claim here and no by-path fallback.
    #[cfg(test)]
    crate::session::persistence::test_seam::run_before_turn_owner_lock(
        &session_info.id.0,
        &crate::session::persistence::session_dir(&session_info),
    );
    let turn_owner_lock = crate::session::turn_owner_lock::TurnOwnerLock::acquire_as(
        &crate::session::persistence::session_dir(&session_info),
        &session_writer,
    )
    .await
    .map_err(crate::session::turn_owner_lock::OwnerLockBusy::into_acp_error)?;
    let (init_tx, init_rx) =
        tokio::sync::oneshot::channel::<Result<SessionInitResult, fuigo_agent::AgentBuildError>>();
    let sid = session_info.id.0.to_string();
    let thread_name = format!("ses-{}", &sid[..sid.len().min(8)]);
    const SESSION_THREAD_STACK_SIZE: usize = 8 * 1024 * 1024;
    // P136: the session thread loads part of the session's config (its hooks); its refusals belong to the
    // session whose setup started it.
    let notice_scope = fuigo_config::key_naming::NoticeScope::current();
    let join_handle = std::thread::Builder::new()
        .name(thread_name)
        .stack_size(SESSION_THREAD_STACK_SIZE)
        .spawn(move || {
            // The thread's last value to drop (design F5 §6.1; box B4): the OS hold below, the actor's turn-owner lock and
            // its event log close before this clone goes, so a freed writer leaves no handle of the session open.
            let _writer_until_thread_end = session_writer.clone();
            // Released when the session's thread ends: after the actor and its last writes.
            let _writer_lock = writer_lock;
            let _notice_scope = notice_scope.map(fuigo_config::key_naming::NoticeScope::enter);
            let (initial_last_compaction, initial_prompt_texts) = {
                let session_dir = crate::session::persistence::session_dir(&session_info);
                let updates_path = session_dir.join("updates.jsonl");
                let initial_last_compaction = {
                    let _timer = crate::instrumentation_timer!(
                        "session.spawn_actor.find_compaction_checkpoint"
                    );
                    crate::session::helpers::replay::find_latest_compaction_checkpoint(
                        &updates_path,
                    )
                    .ok()
                    .flatten()
                    .map(|cp| cp.prompt_index_at_compaction)
                };
                let initial_prompt_texts = {
                    let _timer =
                        crate::instrumentation_timer!("session.spawn_actor.load_user_prompts");
                    SessionActor::load_user_prompts_from_updates(&updates_path).unwrap_or_default()
                };
                (initial_last_compaction, initial_prompt_texts)
            };
            let rt = match build_session_runtime() {
                Ok(rt) => rt,
                Err(e) => {
                    tracing::error!(
                        error = %e,
                        "failed to build session runtime (resource exhaustion?)"
                    );
                    let _ = init_tx.send(Err(fuigo_agent::AgentBuildError::RuntimeBuild(e)));
                    return;
                }
            };
            let local = tokio::task::LocalSet::new();
            let actor_main = async move {
                let _trace_span = parent_traceparent.as_ref().map(|tp| {
                    let meta = serde_json::json!({ "traceparent": tp })
                        .as_object()
                        .cloned()
                        .unwrap_or_default();
                    let span = fuigo_file_utils::trace_context::span_from_meta_traceparent(&meta);
                    span.entered()
                });
                let (handle, permission_events_rx, system_prompt, session_done_rx) =
                    match spawn_session_actor(
                        session_info,
                        gateway,
                        sampling_config,
                        credentials,
                        auth_method_id,
                        auth_manager,
                        attribution_callback,
                        tool_context,
                        mcp_servers,
                        initial_client_mcp_servers,
                        mcp_meta_config_map,
                        parent_mcp_pool,
                        acp_mcp_servers,
                        support_permission,
                        telemetry_enabled,
                        auto_update,
                        persistence,
                        conversation,
                        rewind_points_path,
                        initial_last_compaction,
                        initial_prompt_texts,
                        fs_notify_config,
                        initial_total_tokens,
                        startup_hints,
                        client_type,
                        auto_compact_threshold,
                        system_prompt_label,
                        compaction_mode,
                        compaction_verbatim_input,
                        compaction_tool_choice,
                        two_pass_enabled,
                        buffering_settings,
                        origin_client,
                        codebase_indexes,
                        code_nav_enabled,
                        fs_watch_caps,
                        client_caps,
                        feedback_proxy_url,
                        feedback_user_token,
                        feedback_alpha_test_key,
                        deployment_key,
                        client_terminal_capable,
                        client_fs_capable,
                        gateway_enabled,
                        agent_definition,
                        session_default_agent_profile,
                        skills_config,
                        preloaded_skills,
                        compat,
                        incremental_bash_output,
                        persisted_signals,
                        persisted_plan_mode,
                        persisted_goal_mode,
                        persisted_workflow_runs,
                        persisted_announcement_state,
                        memory_config,
                        loc_tracking_enabled,
                        feedback_flags,
                        managed_mcp_handle,
                        managed_mcp_proxy_base_url,
                        session_model_id,
                        session_yolo_mode,
                        session_auto_mode,
                        session_client_identifier,
                        inference_idle_timeout_secs,
                        max_retries,
                        subagent_rate_limit_max_attempts,
                        web_search_sampling_config,
                        web_fetch_config,
                        image_gen_config,
                        video_gen_config,
                        app_builder_deployer_config,
                        write_file_enabled,
                        active_agent_messages_enabled,
                        subagent_model_inheritance,
                        goal_enabled,
                        background_workflows_enabled,
                        subagents_enabled,
                        subagents_max_depth,
                        workflow_max_concurrent_agents,
                        media_gen_batch_limits,
                        ask_user_question_enabled,
                        client_hooks,
                        prompt_display_cwd,
                        subagent_toggle,
                        persona_summaries,
                        prompt_audience,
                        role_instructions,
                        persona_instructions,
                        disable_web_search,
                        backend_tools_enabled,
                        respect_gitignore,
                        path_not_found_hints,
                        tool_params_json,
                        plugin_registry,
                        plugin_registry_handle,
                        models_manager,
                        inherited_permission_handle,
                        api_key_provider,
                        image_description_model,
                        hook_registry_override,
                        workspace_ops,
                        cli_permission_rules,
                        launch_policy,
                        todo_gate,
                        remote_settings,
                        laziness_debug_log,
                        parent_terminal_backend,
                        parent_scheduler_handle,
                        max_turns,
                        forked_tool_override,
                        is_chat_kind,
                        spawn_ctx,
                        sampling_gate,
                        turn_owner_lock,
                        session_writer,
                    )
                    .await
                    {
                        Ok(result) => result,
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };
                if let Err(Ok(unclaimed)) = init_tx.send(Ok(SessionInitResult {
                    handle,
                    permission_events_rx,
                    system_prompt,
                })) {
                    // The load that asked for this actor was dropped during start-up, so nothing will register it or
                    // ever shut it down; left running it would hold the session's turn-owner lock (and its thread)
                    // for the life of the process. Shut it down the way an idle unload does.
                    tracing::warn!(
                        session_id = %unclaimed.handle.info.id.0,
                        "session start-up finished after its load was abandoned; shutting the unregistered actor down"
                    );
                    let _ = unclaimed.handle.cmd_tx.send(crate::session::SessionCommand::Shutdown(
                        crate::session::ShutdownKind::Graceful,
                    ));
                    drop(unclaimed);
                }
                let _ = session_done_rx.await;
            };
            local.block_on(&rt, actor_main);
            rt.block_on(fuigo_telemetry::session_ctx::drain_at_session_exit());
        });
    let join_handle = match join_handle {
        Ok(h) => h,
        Err(e) => {
            tracing::error!(
                error = %e,
                "failed to spawn session thread (thread/PID limit or memory pressure?)"
            );
            return Err(crate::acp_error::internal_error(format!(
                "failed to spawn session thread: {e}"
            )));
        }
    };
    let init = init_rx
        .await
        .map_err(|_| {
            tracing::error!("Session thread panicked during initialization");
            crate::acp_error::internal_error("session thread panicked during initialization")
        })?
        .map_err(|e| {
            crate::acp_error::internal_error(format!("session initialization failed: {e}"))
        })?;
    Ok((
        init.handle,
        init.permission_events_rx,
        init.system_prompt,
        SessionThread { join_handle },
    ))
}
/// Production [`crate::session::mcp_restart::RestartActions`] impl.
///
/// Captured by the dispatcher task at session startup when `mcp.auto_restart=true`.
/// Holds an `Arc<SessionActor>` plus the dispatcher's `SharedShutdownState` so:
///
/// - `is_stdio_server_configured` resolves against [`SessionActor::is_stdio_server_configured`] (which reads `McpState::configs`).
/// - `is_in_shutting_down` peeks at the dispatcher's set.
/// - `respawn_stdio` delegates to [`SessionActor::respawn_stdio`] (re-runs `start_mcp_server`, handshake, liveness arm, owned_clients swap).
/// - `push_status` forwards directly via the session's gateway.
pub(crate) struct SessionRestartActions {
    session: Arc<SessionActor>,
    shutdown: crate::session::mcp_dispatcher::SharedShutdownState,
}
impl SessionRestartActions {
    pub(crate) fn new(
        session: Arc<SessionActor>,
        shutdown: crate::session::mcp_dispatcher::SharedShutdownState,
    ) -> Self {
        Self { session, shutdown }
    }
}
#[async_trait::async_trait(?Send)]
impl crate::session::mcp_restart::RestartActions for SessionRestartActions {
    #[tracing::instrument(level = "debug", skip_all)]
    async fn is_stdio_server_configured(&self, server: &str) -> bool {
        self.session.is_stdio_server_configured(server).await
    }
    fn is_in_shutting_down(&self, server: &str) -> bool {
        self.shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_shutting_down(server)
    }
    #[tracing::instrument(level = "debug", skip_all)]
    async fn respawn_stdio(&self, server: &str) -> Result<(), String> {
        self.session.respawn_stdio(server, None).await.map(|_| ())
    }
    #[tracing::instrument(level = "debug", skip_all)]
    async fn respawn_owned_stdio(
        &self,
        server: &str,
        id: u64,
    ) -> Result<Option<fuigo_mcp::servers::McpClientEvent>, String> {
        self.session.respawn_stdio(server, Some(id)).await
    }
    async fn is_http_server_configured(&self, server: &str) -> bool {
        self.session.is_http_server_configured(server).await
    }
    #[tracing::instrument(level = "debug", skip_all)]
    async fn reset_http_client(&self, server: &str) -> Result<(), String> {
        self.session.reset_http_client(server).await
    }
    async fn unregister_server_tools(&self, server: &str) -> bool {
        self.session.unregister_server_tools(server).await
    }
    async fn park_deferred(&self, server: &str, cooling: bool) -> bool {
        self.session.park_deferred(server, cooling).await
    }
    fn push_status(&self, payload: &crate::session::mcp_dispatcher::McpServerStatusPayload) {
        crate::session::mcp_restart::forward_status(&self.session.notifications.gateway, payload);
    }
    fn begin_restart(&self, server: &str) -> bool {
        self.shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .begin_restart(server.to_string())
    }
    fn end_restart(&self, server: &str) {
        self.shutdown
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .end_restart(server);
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalBackendKind {
    ReuseParent,
    AcpClient,
    LocalPersistent,
    LocalNonPersistent,
}
/// Whether this session's commands run on the ACP client: its own client terminal, or a parent's it reuses.
fn commands_run_on_client(
    kind: TerminalBackendKind,
    parent: Option<&std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>>,
) -> bool {
    match kind {
        TerminalBackendKind::AcpClient => true,
        TerminalBackendKind::ReuseParent => parent.is_some_and(|p| p.runs_on_client()),
        TerminalBackendKind::LocalPersistent | TerminalBackendKind::LocalNonPersistent => false,
    }
}
fn select_terminal_backend_kind(
    is_subagent: bool,
    has_parent_backend: bool,
    client_terminal_capable: bool,
    has_gateway: bool,
    cursor_harness: bool,
) -> TerminalBackendKind {
    if is_subagent && has_parent_backend {
        TerminalBackendKind::ReuseParent
    } else if client_terminal_capable && has_gateway {
        TerminalBackendKind::AcpClient
    } else if cursor_harness {
        TerminalBackendKind::LocalPersistent
    } else {
        TerminalBackendKind::LocalNonPersistent
    }
}
/// Recovers `prefix_carries_fallback_date` on resume, which skips the prefix rebuild.
/// Fail-safe: any user item with both `<user_info>` and the date marker counts as stamped.
/// It may over-keep the reminder but never suppresses a dated session.
fn resumed_prefix_carries_fallback_date(
    template_surfaces_local_date: bool,
    conversation: &[ConversationItem],
) -> bool {
    if template_surfaces_local_date {
        return false;
    }
    conversation.iter().any(|item| {
        let ConversationItem::User(u) = item else {
            return false;
        };
        let contains = |needle: &str| {
            u.content.iter().any(|part| {
                matches!(
                    part,
                    fuigo_sampling_types::conversation::ContentPart::Text { text }
                        if text.contains(needle)
                )
            })
        };
        contains("<user_info>") && contains(crate::session::user_message::USER_INFO_DATE_MARKER)
    })
}
#[cfg(test)]
mod resumed_prefix_fallback_tests {
    use super::resumed_prefix_carries_fallback_date;
    use crate::session::user_message::USER_INFO_DATE_MARKER;
    use fuigo_sampling_types::conversation::ConversationItem;
    #[test]
    fn resumed_prefix_fallback_detection_is_fail_safe() {
        let with_date = vec![ConversationItem::user(format!(
            "<user_info>\n{USER_INFO_DATE_MARKER} 2024-01-01\n</user_info>"
        ))];
        let without_date = vec![ConversationItem::user(
            "<user_info>\nWorkspace: /x\n</user_info>",
        )];
        let spoofed_leading_user_info = vec![
            ConversationItem::user("<user_info>\nWorkspace: /x\n</user_info>"),
            ConversationItem::user(format!(
                "<user_info>\n{USER_INFO_DATE_MARKER} 2024-01-01\n</user_info>"
            )),
        ];
        let leading_noise = vec![
            ConversationItem::user("project instructions: do the thing"),
            ConversationItem::user(format!(
                "<user_info>\n{USER_INFO_DATE_MARKER} 2024-01-01\n</user_info>"
            )),
        ];
        assert!(resumed_prefix_carries_fallback_date(false, &with_date));
        assert!(!resumed_prefix_carries_fallback_date(false, &without_date));
        assert!(resumed_prefix_carries_fallback_date(
            false,
            &spoofed_leading_user_info
        ));
        assert!(resumed_prefix_carries_fallback_date(false, &leading_noise));
        assert!(!resumed_prefix_carries_fallback_date(true, &with_date));
    }
}
#[cfg(test)]
mod terminal_backend_select_tests {
    use super::{TerminalBackendKind, commands_run_on_client, select_terminal_backend_kind};
    /// R-30(a) parent case: a subagent reusing a parent's client terminal runs its commands on the client, so it takes
    /// no local snapshot; one reusing a local terminal does.
    #[tokio::test]
    async fn a_subagent_under_a_client_terminal_parent_runs_commands_on_the_client() {
        use fuigo_tools::computer::types::TerminalBackend;
        let kind = select_terminal_backend_kind(true, true, false, false, false);
        assert_eq!(kind, TerminalBackendKind::ReuseParent);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let client: std::sync::Arc<dyn TerminalBackend> =
            std::sync::Arc::new(crate::terminal::AcpTerminalAdapter::new(
                fuigo_acp_lib::AcpAgentGatewaySender::new(tx),
                agent_client_protocol::SessionId::new("parent"),
            ));
        let local: std::sync::Arc<dyn TerminalBackend> =
            std::sync::Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new());
        assert!(commands_run_on_client(kind, Some(&client)));
        assert!(!commands_run_on_client(kind, Some(&local)));
        assert!(commands_run_on_client(TerminalBackendKind::AcpClient, None));
    }
    #[test]
    fn subagent_with_parent_reuses_parent() {
        assert_eq!(
            select_terminal_backend_kind(true, true, true, true, true),
            TerminalBackendKind::ReuseParent
        );
    }
    #[test]
    fn subagent_without_parent_falls_through() {
        assert_eq!(
            select_terminal_backend_kind(true, false, true, true, true),
            TerminalBackendKind::AcpClient
        );
        assert_eq!(
            select_terminal_backend_kind(true, false, false, true, true),
            TerminalBackendKind::LocalPersistent
        );
    }
    #[test]
    fn non_subagent_never_reuses_parent() {
        assert_eq!(
            select_terminal_backend_kind(false, true, false, false, true),
            TerminalBackendKind::LocalPersistent
        );
    }
    #[test]
    fn client_terminal_uses_acp_only_with_gateway() {
        assert_eq!(
            select_terminal_backend_kind(false, false, true, true, true),
            TerminalBackendKind::AcpClient
        );
        assert_eq!(
            select_terminal_backend_kind(false, false, true, false, true),
            TerminalBackendKind::LocalPersistent
        );
    }
    #[test]
    fn local_session_cursor_harness_selects_persistent_backend() {
        assert_eq!(
            select_terminal_backend_kind(false, false, false, false, true),
            TerminalBackendKind::LocalPersistent
        );
        assert_eq!(
            select_terminal_backend_kind(false, false, false, false, false),
            TerminalBackendKind::LocalNonPersistent
        );
    }
}

/// One-time repair of a head 1.0.35 stored while browsing (the bare browsing body, see
/// [`crate::session::browser_mode::is_legacy_browser_head`]): replaced by the session's canonical normal head (its
/// restored client override, else the agent's system prompt) unless the collision guard skips it. Persisted by the
/// spawn's ordinary history write; a repaired head no longer matches, so a later load changes nothing more.
/// F1 cut: in the fork background item, remove each instruction-file span the parent harness marked when the span still
/// verifies and its raw-source digest equals one of the child's reminder files. The marks are one-shot: the field is cleared
/// whether or not anything was cut. Nothing else in the background changes.
pub(super) fn cut_fork_background_duplicates(
    conversation: &mut [ConversationItem],
    child_files: &[fuigo_agent::prompt::agents_md::AgentConfigFile],
) {
    let child: std::collections::HashSet<String> = child_files
        .iter()
        .map(|file| {
            fuigo_agent::prompt::agents_md::rule_source_digest(&file.file_path, &file.content)
        })
        .collect();
    for item in conversation.iter_mut() {
        let ConversationItem::User(user) = item else {
            continue;
        };
        if !matches!(
            user.instruction_provenance,
            Some(fuigo_sampling_types::InstructionProvenance::ForkBackground(
                _
            ))
        ) {
            continue;
        }
        let Some(fuigo_sampling_types::InstructionProvenance::ForkBackground(mut marks)) =
            user.instruction_provenance.take()
        else {
            continue;
        };
        let [ContentPart::Text { text }] = user.content.as_mut_slice() else {
            continue;
        };
        let mut background = text.to_string();
        marks.sort_by(|a, b| b.start.cmp(&a.start));
        let mut cut_floor = background.len();
        let mut cut = false;
        for mark in &marks {
            let (start, end) = (mark.start as usize, mark.end as usize);
            let removable = start < end
                && end <= cut_floor
                && child.contains(&mark.source_digest)
                && background.get(start..end).is_some_and(|bytes| {
                    fuigo_agent::prompt::agents_md::span_digest(bytes) == mark.span_digest
                });
            if removable {
                background.replace_range(start..end, "");
                cut_floor = start;
                cut = true;
            }
        }
        if cut {
            *text = std::sync::Arc::<str>::from(background);
        }
    }
}
/// Drop every `ForkBackground` mark still on the conversation.
pub(super) fn clear_fork_background_marks(conversation: &mut [ConversationItem]) {
    for item in conversation.iter_mut() {
        if let ConversationItem::User(user) = item
            && matches!(
                user.instruction_provenance,
                Some(fuigo_sampling_types::InstructionProvenance::ForkBackground(
                    _
                ))
            )
        {
            user.instruction_provenance = None;
        }
    }
}

/// The scheduler handle an agent's toolset holds in its resources (the scheduler actor that toolset runs, or the parent's
/// for a child).
pub(super) async fn toolset_scheduler_handle(
    agent: &fuigo_agent::Agent,
) -> Option<fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle> {
    let toolset = agent.tool_bridge().toolset();
    let res = toolset.resources.lock().await;
    res.get::<fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerHandle>()
        .cloned()
}
pub(super) async fn repair_legacy_browser_head(
    conversation: &mut Vec<ConversationItem>,
    session_info: &SessionInfo,
    agent: &fuigo_agent::Agent,
    system_prompt: &str,
    cwd: &std::path::Path,
) {
    let Some(ConversationItem::System(sys)) = conversation.first() else {
        return;
    };
    if !crate::session::browser_mode::is_legacy_browser_head(&sys.content) {
        return;
    }
    let replacement = crate::session::acp_session::initial_system_prompt_override(session_info)
        .unwrap_or_else(|| system_prompt.to_owned());
    let allowed = crate::session::browser_mode::legacy_repair_allowed(&replacement, cwd, |defs| {
        (
            defs.iter()
                .map(|def| agent.prompt_context_for_definition(def))
                .collect(),
            std::sync::Arc::clone(agent.tool_bridge()),
        )
    })
    .await;
    if allowed {
        let _ = fuigo_chat_state::conversation_util::replace_or_insert_system_head(
            conversation,
            &replacement,
        );
        tracing::info!(session_id = %session_info.id.0, "repaired a stored browser-mode system head from an earlier version");
    }
}

/// The session's hunk tracker with the writer its rejects go through: each one is recorded in `tracker`, the records
/// `/rewind` reads, and saved with them.
pub(super) fn with_reject_writer(
    hunk_tracker: fuigo_hunk_tracker::HunkTrackerHandle,
    cwd: std::path::PathBuf,
    tracker: Arc<FileStateTracker>,
    persistence_tx: tokio::sync::mpsc::UnboundedSender<crate::session::persistence::PersistenceMsg>,
) -> fuigo_hunk_tracker::HunkTrackerHandle {
    hunk_tracker.with_reject_writer(fuigo_workspace::session::reject_write::reject_writer(
        move || cwd.clone(),
        tracker,
        move |row| {
            let _ = persistence_tx.send(crate::session::persistence::PersistenceMsg::RewindPoint(
                row,
            ));
        },
    ))
}
