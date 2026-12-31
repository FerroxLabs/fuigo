#![allow(dead_code)]
use super::*;
pub(crate) fn completion_identity(actor: &SessionActor) -> std::rc::Rc<()> {
    actor
        .state
        .try_lock()
        .expect("uncontended test state")
        .running_task
        .as_ref()
        .map(|task| task.identity.clone())
        .unwrap_or_else(|| std::rc::Rc::new(()))
}
/// P42: an origin that may receive the session token in this test binary (`Config::install_test_trusted_origins`).
/// Session-auth tests about refresh/recovery mechanics must aim here: since P42 an `http://` or loopback
/// `base_url` never receives the session token, so it can no longer stand in for "the session endpoint".
pub(crate) const P42_CONFIGURED_ORIGIN: &str = "https://api.fluxrouter.ai/v1";
#[cfg(test)]
pub(crate) fn test_auth_method_id(id: &str) -> crate::agent::auth_method::SharedAuthMethodId {
    crate::agent::auth_method::new_shared_auth_method_id(Some(acp::AuthMethodId::new(id)))
}
#[cfg(test)]
pub(crate) fn noop_observability_bridge() -> fuigo_computer_hub_sdk::ObservabilityBridge {
    fuigo_computer_hub_sdk::ObservabilityBridge::new(
        None,
        fuigo_tool_protocol::SessionId::new("test").expect("valid"),
    )
}
#[cfg(test)]
pub(crate) async fn test_agent_default() -> fuigo_agent::Agent {
    test_agent_with_tools(vec![]).await
}
#[cfg(test)]
pub(crate) async fn test_agent_backend_search(
    hosted_tools: Vec<fuigo_sampling_types::HostedTool>,
) -> fuigo_agent::Agent {
    let base = test_agent_default().await;
    fuigo_agent::Agent::new(
        base.definition().clone(),
        fuigo_agent::PromptContext::default(),
        String::new(),
        base.tool_bridge().clone(),
        fuigo_agent::ReminderPolicy::default(),
        fuigo_agent::CompactionPolicy::default(),
        hosted_tools,
        true,
    )
}
#[cfg(test)]
pub(crate) async fn test_agent_with_goal_tool() -> fuigo_agent::Agent {
    use fuigo_tools::implementations::fuigo_build::update_goal::UpdateGoalTool;
    use fuigo_tools::registry::types::ToolConfig;
    test_agent_with_tools(vec![ToolConfig::for_tool::<UpdateGoalTool>()]).await
}
#[cfg(test)]
pub(crate) async fn test_fuigo_build_agent_with_todo() -> fuigo_agent::Agent {
    use fuigo_tools::implementations::fuigo_build::todo::TodoWriteTool;
    use fuigo_tools::registry::types::ToolConfig;
    test_agent_with_tools(vec![ToolConfig::for_tool::<TodoWriteTool>()]).await
}
#[cfg(test)]
pub(crate) async fn test_agent_with_active_message_tool() -> fuigo_agent::Agent {
    use fuigo_tools::implementations::fuigo_build::send_subagent_message::SendSubagentMessageTool;
    use fuigo_tools::implementations::fuigo_build::todo::TodoWriteTool;
    use fuigo_tools::registry::types::ToolConfig;
    test_agent_with_tools(vec![
        ToolConfig::for_tool::<SendSubagentMessageTool>(),
        ToolConfig::for_tool::<TodoWriteTool>(),
    ])
    .await
}
#[cfg(test)]
pub(crate) async fn test_agent_with_plan_tools() -> fuigo_agent::Agent {
    use fuigo_tools::implementations::fuigo_build::enter_plan_mode::EnterPlanModeTool;
    use fuigo_tools::implementations::fuigo_build::exit_plan_mode::ExitPlanModeTool;
    use fuigo_tools::registry::types::ToolConfig;
    test_agent_with_tools(vec![
        ToolConfig::for_tool::<EnterPlanModeTool>(),
        ToolConfig::for_tool::<ExitPlanModeTool>(),
    ])
    .await
}
#[cfg(test)]
pub(crate) async fn test_agent_with_tools(
    tools: Vec<fuigo_tools::registry::types::ToolConfig>,
) -> fuigo_agent::Agent {
    test_agent_from_config(
        fuigo_tools::registry::types::ToolServerConfig {
            tools,
            behavior_preset: None,
        },
        fuigo_agent::AgentDefinition::default_fuigo_build(),
        std::sync::Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
    )
    .await
}
#[cfg(test)]
pub(crate) async fn test_agent_with_user_message_template(
    template: fuigo_agent::prompt::user_message::UserMessageTemplate,
) -> fuigo_agent::Agent {
    let mut definition = fuigo_agent::AgentDefinition::default_fuigo_build();
    definition.user_message_template = template;
    test_agent_from_config(
        fuigo_tools::registry::types::ToolServerConfig {
            tools: vec![],
            behavior_preset: None,
        },
        definition,
        std::sync::Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
    )
    .await
}
/// An agent whose definition requires `tool` to be called before a turn may end, recovering up to `max_retries` times (1 ms apart).
#[cfg(test)]
pub(crate) async fn test_agent_with_completion_requirement(
    tool: &str,
    max_retries: u32,
) -> fuigo_agent::Agent {
    let mut definition = fuigo_agent::AgentDefinition::default_fuigo_build();
    definition.completion_requirement = Some(fuigo_agent::config::CompletionRequirement {
        tool: tool.to_string(),
        reminder: format!("You must call `{tool}` before you finish."),
        recovery: Some(fuigo_agent::config::RecoveryPolicy {
            max_retries,
            base_delay_ms: 1,
            max_delay_ms: 1,
        }),
    });
    test_agent_from_config(
        fuigo_tools::registry::types::ToolServerConfig {
            tools: vec![],
            behavior_preset: None,
        },
        definition,
        std::sync::Arc::new(fuigo_tools::computer::local::LocalTerminalBackend::new()),
    )
    .await
}
#[cfg(test)]
pub(crate) async fn test_agent_from_config(
    config: fuigo_tools::registry::types::ToolServerConfig,
    definition: fuigo_agent::AgentDefinition,
    backend: std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>,
) -> fuigo_agent::Agent {
    test_agent_from_config_owned(config, definition, backend, None).await
}
/// [`test_agent_from_config`] whose shell commands are owned by `owner_session_id`, as in a real session: the terminal
/// tags each foreground command with it, and an owner-scoped kill matches on it.
#[cfg(test)]
pub(crate) async fn test_agent_from_config_owned(
    config: fuigo_tools::registry::types::ToolServerConfig,
    definition: fuigo_agent::AgentDefinition,
    backend: std::sync::Arc<dyn fuigo_tools::computer::types::TerminalBackend>,
    owner_session_id: Option<String>,
) -> fuigo_agent::Agent {
    use fuigo_tools::computer::local::LocalFs;
    use fuigo_tools::computer::types::AsyncFileSystem;
    use fuigo_tools::notification::ToolNotificationHandle;
    use fuigo_tools::registry::types::SessionContext;
    let builder = crate::tools::bridge::ToolBridge::get_builder();
    let fs: std::sync::Arc<dyn AsyncFileSystem> = std::sync::Arc::new(LocalFs);
    let ctx = SessionContext {
        backend,
        fs,
        cwd: std::path::PathBuf::from("/tmp"),
        session_folder: std::env::temp_dir().join("fuigo-test"),
        session_env: std::sync::Arc::new(std::collections::HashMap::new()),
        notification_handle: ToolNotificationHandle::noop(),
        owner_session_id,
        subagent: None,
        parent_scheduler_handle: None,
        skills: vec![],
        session_writer: None,
        // No state file: one shared /tmp file leaked a due /loop task into every test scheduler, stalling it 10 s
        state_path: std::path::PathBuf::new(),
        memory_backend: None,
        web_search_config: Default::default(),
        web_fetch_config: Default::default(),
        lsp: None,
        image_gen_config: Default::default(),
        video_gen_config: Default::default(),
        app_builder_deployer_config: Default::default(),
        api_key_provider: None,
        auth_provider: None,
        attribution_callback: None,
        dispatch_gate: None,
        system_reminder_tag: fuigo_tools::reminders::DEFAULT_REMINDER_TAG,
    };
    let tool_bridge = crate::tools::bridge::ToolBridge::finalize_builder(builder, config, ctx)
        .await
        .expect("finalize_builder should succeed for tests");
    #[allow(clippy::arc_with_non_send_sync)]
    let tool_bridge = std::sync::Arc::new(tool_bridge);
    fuigo_agent::Agent::new(
        definition,
        fuigo_agent::PromptContext::default(),
        String::new(),
        tool_bridge,
        fuigo_agent::ReminderPolicy::default(),
        fuigo_agent::CompactionPolicy::default(),
        vec![],
        false,
    )
}
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct DummyTerminal;
#[cfg(test)]
#[async_trait::async_trait]
impl crate::terminal::AsyncTerminalRunner for DummyTerminal {
    async fn run(
        &self,
        _request: crate::terminal::runner::TerminalRunRequest,
    ) -> Result<crate::terminal::runner::TerminalRunResult, crate::terminal::runner::TerminalError>
    {
        Err(crate::terminal::runner::TerminalError::Other(
            "dummy terminal".into(),
        ))
    }
}
#[cfg(test)]
pub(crate) async fn create_test_actor_ex(
    total_tokens: u64,
    context_window: u64,
    threshold_percent: u8,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
    persistence_tx: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
) -> (
    SessionActor,
    tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
) {
    crate::agent::folder_trust::install_project_agent_trust();
    create_test_actor_with_terminal(
        total_tokens,
        context_window,
        threshold_percent,
        gateway_tx,
        persistence_tx,
        Arc::new(DummyTerminal {}),
    )
    .await
}
/// The test actor's chat-state actor, with `persistence` behind it (the test actor itself uses
/// [`fuigo_chat_state::NullChatPersistence`]).
#[cfg(test)]
pub(crate) fn spawn_test_chat_state(
    context_window: u64,
    persistence: Box<dyn fuigo_chat_state::ChatPersistence>,
) -> fuigo_chat_state::ChatStateHandle {
    let (chat_event_tx, _chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
    fuigo_chat_state::ChatStateActor::spawn(
        vec![],
        fuigo_sampling_types::SamplingConfig {
            base_url: fuigo_test_support::refused_loopback_url(),
            model: "test".to_string(),
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            max_retries: None,
            api_backend: Default::default(),
            extra_headers: Default::default(),
            query_params: Default::default(),
            env_http_headers: Default::default(),
            context_window: std::num::NonZeroU64::new(context_window)
                .expect("test context_window must be non-zero"),
            max_request_bytes: None,
            reasoning_effort: None,
            stream_tool_calls: None,
            mtls_cert_dir: None,
            prompt_cache_ttl: None,
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        },
        persistence,
        chat_event_tx,
        tokio_util::sync::CancellationToken::new(),
    )
}
#[cfg(test)]
pub(crate) async fn create_test_actor_with_terminal(
    total_tokens: u64,
    context_window: u64,
    threshold_percent: u8,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
    persistence_tx: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
    terminal: Arc<dyn crate::terminal::AsyncTerminalRunner>,
) -> (
    SessionActor,
    tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
) {
    crate::agent::folder_trust::install_project_agent_trust();
    let cwd = fuigo_paths::AbsPathBuf::new(crate::test_support::abs_tmp()).unwrap();
    let fs = Arc::new(fuigo_workspace::file_system::MockFs::new(cwd.to_path_buf()));
    let (hunk_tx, _hunk_rx) = tokio::sync::mpsc::unbounded_channel();
    // Production dispatch and permission registries are keyed by session ID.
    // Parallel actors must never share another prompt's terminal state.
    let session_id = format!("test-actor-{}", uuid::Uuid::new_v4());
    let hunk_tracker_handle = fuigo_hunk_tracker::HunkTrackerActor::spawn(
        session_id.clone(),
        cwd.to_path_buf(),
        hunk_tx,
        fuigo_hunk_tracker::TrackingMode::AgentOnly,
        tokio_util::sync::CancellationToken::new(),
    );
    let mut tool_context =
        ToolContext::new(cwd.clone(), None, None, fs, terminal, hunk_tracker_handle);
    tool_context.task_completion_reservations =
        Some(fuigo_tools::reminders::task_completion::TaskCompletionReservations::default());
    tool_context.task_wake_suppressed =
        Some(fuigo_tools::reminders::task_completion::TaskWakeSuppressed::default());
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
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel::<SessionEvent>();
    let chat_state_handle = spawn_test_chat_state(
        context_window,
        Box::new(fuigo_chat_state::NullChatPersistence),
    );
    chat_state_handle.record_token_usage(total_tokens);
    let actor = SessionActor {
        held_wakes: Default::default(),
        refusal_prompt: Arc::new(std::sync::Mutex::new(
            fuigo_sampling_types::refusal::PromptSM::new(false),
        )),
        repo_status_prefetch: crate::session::repo_status_prefix::RepoStatusPrefetchState::default(
        ),
        transient_retry_enabled: true,
        transient_retries_prompt_total: std::cell::Cell::new(0),
        system_prompt_override: Default::default(),
        read_dedupe: std::cell::RefCell::new(crate::session::read_dedupe::ReadDedupeCache::new(
            crate::session::read_dedupe::PruneMirror::disabled(),
        )),
        transient_episode_start: std::cell::Cell::new(None),
        status_wake: Default::default(),
        me: std::sync::Weak::new(),
        session_info: SessionInfo {
            id: acp::SessionId::new(session_id),
            cwd: cwd.as_str().to_string(),
        },
        auth_method_id: test_auth_method_id("test-auth"),
        model_auth_memo: std::cell::RefCell::new(None),
        attribution_callback: None,
        auth_manager: None,
        is_chat_kind: false,
        state,
        notifications: NotificationSender {
            gateway: GatewaySender::new(gateway_tx),
            gateway_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            persistence_tx,
            disk_full: crate::session::notifications::idle_disk_full_rx(),
            client_caps: crate::session::notifications::SessionClientCaps::new(false, true),
        },
        permissions: fuigo_workspace::permission::PermissionHandle::allow_all(),
        tool_context,
        deny_read_globs: Vec::new(),
        mcp_state: Arc::new(TokioMutex::new(McpState::new(vec![]))),
        mcp_strategy: std::cell::Cell::new(McpInitStrategy::Blocking),
        delivery_tools: std::cell::RefCell::new(Vec::new()),
        attach_non_interactive: std::rc::Rc::new(std::cell::Cell::new(false)),
        commands_on_client: false,
        chat_state_handle,
        unattributed_background_usage: std::sync::atomic::AtomicBool::new(false),
        turn_thought_text_emitted: std::sync::atomic::AtomicBool::new(false),
        unaccepted_output: Default::default(),
        current_prompt_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
        pending_interactions: std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::HashMap::new(),
        )),
        telemetry_enabled: false,
        supports_backend_search: std::cell::Cell::new(false),
        programmatic_tool_calling: std::cell::Cell::new(false),
        tool_overrides: std::cell::RefCell::new(None),
        resolved_tool_overrides: std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        compactions_remaining: std::cell::Cell::new(None),
        compaction_at_tokens: std::cell::Cell::new(None),
        doom_loop_recovery: None,
        doom_loop_turn_tally: Default::default(),
        file_state_tracker: Arc::new(FileStateTracker::new()),
        rewind_pending_prompt: std::sync::Mutex::new(None),
        startup_hints: StartupHints::default(),
        permission_mode_order: Default::default(),
        forked_tool_override: None,
        compaction: crate::session::compaction_config::CompactionConfig {
            threshold_percent: std::cell::Cell::new(threshold_percent),
            threshold_source: std::cell::RefCell::new(threshold_percent.into()),
            force_compact: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            context_window_override: None,
            context_window_selection: Default::default(),
            count: std::sync::atomic::AtomicU64::new(0),
            auto_compact_suppressed: std::sync::atomic::AtomicU8::new(0),
            overflow_compactions_since_response: std::cell::Cell::new(0),
            ineffective: Default::default(),
            size_floor: Default::default(),
            size_refused: Default::default(),
            left_out: Default::default(),
            previous_model: std::cell::Cell::new(None),
            compaction_mode: fuigo_chat_state::CompactionMode::Transcript,
            verbatim_input: true,
            tool_choice: crate::util::config::CompactionToolChoice::Auto,
            prefire: crate::session::compaction_config::PrefireState::default(),
            prefix_released: std::sync::atomic::AtomicBool::new(false),
            density: Default::default(),
            flux_cap: Default::default(),
            cut_notice: Default::default(),
            idle: Default::default(),
            cancel: Default::default(),
        },
        memory: crate::session::memory_state::SessionMemory {
            suspended_storage: std::cell::RefCell::new(None),
            flush_config: crate::config::MemoryFlushConfig::default(),
            is_flushing: std::sync::atomic::AtomicBool::new(false),
            last_flush_compaction: std::sync::atomic::AtomicU64::new(0),
            storage: std::cell::RefCell::new(None),
            save_on_end: true,
            backend_params: None,
            initial_injection_config: Default::default(),
            context_injected: std::sync::atomic::AtomicBool::new(false),
            flush_count: std::sync::atomic::AtomicU64::new(0),
            last_flush_content: std::cell::RefCell::new(None),
            flush_success_count: std::sync::atomic::AtomicU64::new(0),
            flush_error_count: std::sync::atomic::AtomicU64::new(0),
            search_counter: std::cell::RefCell::new(None),
            injection_count: std::sync::atomic::AtomicU64::new(0),
            compaction_recovery_count: std::sync::atomic::AtomicU64::new(0),
            chunks_added: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            dream_config: Default::default(),
            dream_count: std::sync::atomic::AtomicU64::new(0),
            dream_success_count: std::sync::atomic::AtomicU64::new(0),
            dream_error_count: std::sync::atomic::AtomicU64::new(0),
        },
        session_start: std::time::Instant::now(),
        inference_idle_timeout: Duration::from_secs(300),
        uncharged_401_park_enabled: true,
        max_retries: 3,
        rate_limit_waits: crate::session::acp_session::RateLimitWaitConfig::default(),
        max_turns: None,
        pending_interjections: InterjectionBuffer::new(),
        pending_skill_reminders: Mutex::new(Vec::new()),
        idle_flush_timeout: None,
        dream_check_timeout: None,
        last_idle_flush_conversation_len: std::sync::atomic::AtomicUsize::new(0),
        event_tx,
        buffering_settings: None,
        client_identifier: None,
        origin_client: None,
        feedback_manager: Arc::new(FeedbackManager::local_only("test-session")),
        upload_queue: Arc::new(OnceLock::new()),
        sync_loop_cancel: None,
        agent: std::cell::RefCell::new(test_agent_default().await),
        last_reported_branch: std::sync::Arc::new(parking_lot::Mutex::new(None)),
        git_head_enabled: false,
        status_line_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        models_manager: Default::default(),
        display_cwd: std::sync::OnceLock::new(),
        active_agent_type: parking_lot::Mutex::new(None),
        queue_exit_reminder_on_approved_exit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        active_skill: parking_lot::Mutex::new(None),
        ship_guard: Default::default(),
        admin_policy_watch: Default::default(),
        current_prompt_mode: Arc::new(parking_lot::Mutex::new(PromptMode::Agent)),
        turn_start_prompt_mode: parking_lot::Mutex::new(PromptMode::Agent),
        turn_prompt_mode: Arc::new(parking_lot::Mutex::new(PromptMode::Agent)),
        plan_mode: Arc::new(parking_lot::Mutex::new(
            crate::session::plan_mode::PlanModeTracker::new(std::path::PathBuf::from(
                "/tmp/test-session",
            )),
        )),
        goal_enabled: false,
        background_workflows_enabled: false,
        goal_harness_enabled: std::sync::atomic::AtomicBool::new(false),
        goal_harness_availability_reconciled: std::sync::atomic::AtomicBool::new(false),
        goal_tracker: Arc::new(parking_lot::Mutex::new(
            crate::session::goal_tracker::GoalTracker::new(std::path::PathBuf::from(
                "/tmp/test-session",
            )),
        )),
        goal_turn_task_ids: parking_lot::Mutex::new(std::collections::HashSet::new()),
        goal_continuation_streak: std::sync::atomic::AtomicU32::new(0),
        goal_blocked_streak: std::sync::atomic::AtomicU32::new(0),
        goal_update_rx: std::cell::RefCell::new(None),
        goal_update_tx: tokio::sync::mpsc::unbounded_channel().0,
        workflow_manager: crate::session::workflow::manager::WorkflowManager::test_bundle().0,
        workflow_launch_tx: tokio::sync::mpsc::unbounded_channel().0,
        goal_classifier_enabled: false,
        goal_planner_enabled: false,
        goal_summary_enabled: false,
        goal_verifier_skeptic_count: 1,
        goal_role_models: Default::default(),
        goal_use_current_model_only: false,
        goal_classifier_max_runs: crate::session::goal_classifier::GOAL_CLASSIFIER_MAX_RUNS_DEFAULT,
        goal_strategist_every: 5,
        goal_reverify_after: crate::session::acp_session::GOAL_REVERIFY_AFTER_DEFAULT,
        goal_plan_reconciled: std::sync::atomic::AtomicBool::new(false),
        pending_classifier_completions: parking_lot::Mutex::new(std::collections::VecDeque::new()),
        goal_classifier_in_flight: std::sync::atomic::AtomicBool::new(false),
        managed_mcp_handle: Default::default(),
        initial_client_mcp_servers: Default::default(),
        tool_metadata_snapshot: Arc::new(std::sync::Mutex::new(Default::default())),
        mcp_announcements: Default::default(),
        peer_admission: crate::session::peer_admission::PeerAdmissionState::unmetered(),
        mcp_reminder_mode: McpReminderMode::Delta,
        mcp_reminder_dirty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        mcp_connecting_reminder_injected: std::cell::Cell::new(false),
        mcp_handshakes_done: Arc::new(tokio::sync::Notify::new()),
        user_input_generation: std::sync::atomic::AtomicU64::new(0),
        laziness_debug_log: None,
        last_live_orphan_reconcile: std::cell::Cell::new(None),
        deferred_prefix: TaskSlot::new(),
        instructions_built_trusted: std::cell::Cell::new(true),
        withheld_pending: std::cell::Cell::new(false),
        head_holder_owed: std::cell::Cell::new(false),
        trust_reply_wait_armed: std::cell::Cell::new(false),
        start_reserved: std::rc::Rc::new(std::cell::Cell::new(false)),
        plan_restore_holds: std::cell::Cell::new(0),
        owns_permission_manager: true,
        extension_registry: fuigo_agent_lifecycle::LocalExtensionRegistry::default(),
        last_announced_local_date: std::cell::Cell::new(chrono::Local::now().date_naive()),
        prefix_carries_fallback_date: std::cell::Cell::new(false),
        last_search_prompt_index: std::sync::atomic::AtomicI64::new(-1),
        last_api_request_at: std::sync::atomic::AtomicI64::new(0),
        hook_watch: Default::default(),
        hook_registry: std::cell::RefCell::new(None),
        hook_registry_live: Default::default(),
        plugin_registry_live: Default::default(),
        mcp_merge: Default::default(),
        scheduler_handle_live: Default::default(),
        turn_report: Default::default(),
        session_start_context: Default::default(),
        turn_abort: Default::default(),
        turn_end_tx: Default::default(),
        client_hooks: Default::default(),
        hook_resolved_workspace_root: String::new(),
        vcs_kind: fuigo_workspace::session::git::VcsKind::Git,
        hook_load_errors: std::cell::RefCell::new(Vec::new()),
        plugin_registry: std::cell::RefCell::new(None),
        plugin_registry_handle: None,
        events: crate::session::events::EventTracker::new_at(tempfile::tempdir().unwrap().path()),
        _turn_owner_lock: None,
        observability_bridge: noop_observability_bridge(),
        current_turn_number: std::cell::Cell::new(0),
        last_recap_main_turn: std::cell::Cell::new(0),
        recap_in_flight: std::cell::Cell::new(false),
        recap_epoch: std::cell::Cell::new(0),
        turn_summary_task: std::cell::RefCell::new(None),
        turn_summary_generation: std::cell::Cell::new(0),
        turn_summary_origin: Default::default(),
        title_refresh_task: std::cell::RefCell::new(None),
        title_refresh_generation: std::cell::Cell::new(0),
        next_title_refresh_idx: std::cell::Cell::new(0),
        turn_summary_enabled: crate::session::post_turn_display::PostTurnGate::Off,
        title_refresh_enabled: crate::session::post_turn_display::PostTurnGate::Off,
        last_sent_tool_specs: std::cell::RefCell::new(None),
        code_mode: Default::default(),
        screen: None,
        last_switch_auto: std::cell::Cell::new(false),
        session_turn_active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        streaming_turn_capture: parking_lot::Mutex::new(StreamingTurnCapture::default()),
        turn_stream_drained: parking_lot::Mutex::new(std::collections::HashMap::new()),
        pending_image_strip: parking_lot::Mutex::new(HashMap::new()),
        image_strip_rewrite_barrier: ImageStripRewriteBarrier::new(),
        sampler_handle: fuigo_sampler::SamplerHandle::noop(),
        sampling_gate: None,
        rebuild_spec: crate::session::agent_rebuild::test_rebuild_spec_default(),
        image_description_model: crate::test_support::TEST_MODEL.to_owned(),
        image_describe_cache: Arc::new(crate::session::image_describe::ImageDescribeCache::new()),
        subagent_token_records: parking_lot::Mutex::new(HashMap::new()),
        workspace_ops: fuigo_workspace::WorkspaceOps::for_test(),
        trace_config_template: std::cell::RefCell::new(None),
    };
    if let Some(reservations) = actor.tool_context.task_completion_reservations.clone() {
        actor
            .tool_bridge_handle()
            .update_resource(reservations)
            .await;
    }
    if let Some(gate) = actor.tool_context.task_wake_suppressed.clone() {
        actor.tool_bridge_handle().update_resource(gate).await;
    }
    (actor, event_rx)
}
/// Give a test actor the writer every production actor carries (design F5 §5.5: spawn builds its `AgentRebuildSpec`
/// with `session_writer: Some`). `test_rebuild_spec_default` has none, so a test that exercises a session-folder write
/// claims one here, under a fresh id, for the actor's own folder (its first write creates the folder).
pub(crate) fn give_test_writer(actor: &mut SessionActor) {
    let dir = crate::session::persistence::session_dir(&actor.session_info);
    let writer =
        fuigo_session_writer::SessionWriter::try_claim(uuid::Uuid::now_v7().to_string(), dir)
            .expect("claim");
    std::sync::Arc::get_mut(&mut actor.rebuild_spec)
        .expect("the test actor's spec is unshared")
        .session_writer = Some(writer);
}
#[cfg(test)]
pub(crate) async fn create_test_actor(
    total_tokens: u64,
    context_window: u64,
    threshold_percent: u8,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
    persistence_tx: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
) -> SessionActor {
    create_test_actor_ex(
        total_tokens,
        context_window,
        threshold_percent,
        gateway_tx,
        persistence_tx,
    )
    .await
    .0
}
#[cfg(test)]
pub(crate) fn user_item_with_rx(
    id: &str,
    owner: &str,
) -> (InputItem, oneshot::Receiver<PromptTurnResult>) {
    let (respond_to, rx) = oneshot::channel();
    let text = format!("text for {id}");
    let item = InputItem {
        prompt_id: id.to_string(),
        prompt_blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(text.clone()))],
        prompt_mode: PromptMode::Agent,
        trace_gcs_config: None,
        artifact_tracker: None,
        client_identifier: Some(owner.to_string()),
        screen_mode: None,
        verbatim: false,
        json_schema: None,
        input_origin: InputOrigin::new(crate::session::PromptOrigin::User),
        task_wake_fallback: None,
        tool_overrides_update: None,
        respond_to,
        persist_ack: None,
        parsed_prompt_tx: None,
        initial_child_prompt_ready: None,
        queue_meta: Some(crate::session::prompt_queue::QueueEntryMeta {
            id: id.to_string(),
            version: 0,
            owner: Some(owner.to_string()),
            last_editor: None,
            kind: "prompt".to_string(),
            text,
            combined_texts: None,
        }),
        queue_mutation_policy: QueueMutationPolicy::editable(),
        send_now: false,
        traceparent: None,
    };
    (item, rx)
}
#[cfg(test)]
pub(crate) fn user_item(id: &str, owner: &str) -> InputItem {
    user_item_with_rx(id, owner).0
}
/// A protected queue row exactly as `admit_parent_agent_message` builds it:
/// `PromptOrigin::ParentAgentMessage`, visible-but-not-editable, not send-now.
#[cfg(test)]
pub(crate) fn parent_agent_message_item(
    message_id: &str,
    text: &str,
) -> (InputItem, oneshot::Receiver<PromptTurnResult>) {
    let (respond_to, rx) = oneshot::channel();
    let prompt_id = format!("parent-message-{message_id}");
    let item = InputItem {
        prompt_id: prompt_id.clone(),
        prompt_blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(
            text.to_string(),
        ))],
        prompt_mode: PromptMode::Agent,
        trace_gcs_config: None,
        artifact_tracker: None,
        client_identifier: None,
        screen_mode: None,
        verbatim: false,
        json_schema: None,
        input_origin: InputOrigin::new(crate::session::PromptOrigin::ParentAgentMessage {
            message_id: message_id.to_string(),
            sender_session_id: "root-session".to_string(),
        }),
        task_wake_fallback: None,
        tool_overrides_update: None,
        respond_to,
        persist_ack: None,
        parsed_prompt_tx: None,
        initial_child_prompt_ready: None,
        queue_meta: Some(crate::session::prompt_queue::QueueEntryMeta {
            id: prompt_id,
            version: 0,
            owner: None,
            last_editor: None,
            kind: "parent_agent_message".to_string(),
            text: text.to_string(),
            combined_texts: None,
        }),
        queue_mutation_policy: QueueMutationPolicy::new(true, false),
        send_now: false,
        traceparent: None,
    };
    (item, rx)
}
#[cfg(test)]
pub(crate) fn input_with_origin_rx(
    prompt_id: &str,
    origin: crate::session::PromptOrigin,
) -> (InputItem, oneshot::Receiver<PromptTurnResult>) {
    let (respond_to, rx) = oneshot::channel();
    let verbatim = origin.is_synthetic();
    let input_origin = InputOrigin::new(origin);
    let item = InputItem {
        prompt_id: prompt_id.to_string(),
        prompt_blocks: vec![],
        prompt_mode: PromptMode::Agent,
        trace_gcs_config: None,
        artifact_tracker: None,
        client_identifier: None,
        screen_mode: None,
        verbatim,
        json_schema: None,
        input_origin,
        task_wake_fallback: None,
        tool_overrides_update: None,
        respond_to,
        persist_ack: None,
        parsed_prompt_tx: None,
        initial_child_prompt_ready: None,
        queue_meta: None,
        queue_mutation_policy: QueueMutationPolicy::hidden(),
        send_now: false,
        traceparent: None,
    };
    (item, rx)
}
#[cfg(test)]
pub(crate) fn queue_input_request(
    prompt_blocks: Vec<acp::ContentBlock>,
    prompt_id: &str,
    respond_to: oneshot::Sender<PromptTurnResult>,
) -> QueueInputRequest {
    QueueInputRequest::from_legacy_prompt_id(
        prompt_blocks,
        prompt_id.to_string(),
        PromptMode::Agent,
        respond_to,
    )
}
#[cfg(test)]
pub(crate) fn running_task_stub(prompt_id: &str) -> AgentTask {
    AgentTask::new(
        prompt_id,
        tokio::task::spawn_local(async {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        })
        .abort_handle(),
    )
}
#[cfg(test)]
pub(crate) async fn build_actor() -> (
    std::sync::Arc<SessionActor>,
    tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) {
    let (gateway_tx, gateway_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _prx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let actor =
        std::sync::Arc::new(create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await);
    (actor, gateway_rx)
}
#[cfg(test)]
pub(crate) fn test_image_content() -> acp::ImageContent {
    use base64::Engine as _;
    use image::{ImageBuffer, Rgba};
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(32, 32, Rgba([128, 64, 32, 255]));
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    acp::ImageContent::new(
        base64::engine::general_purpose::STANDARD.encode(&buf),
        "image/png".to_string(),
    )
}
#[cfg(test)]
pub(crate) fn set_goal_harness_for_tests(actor: &SessionActor) {
    actor
        .goal_harness_enabled
        .store(true, std::sync::atomic::Ordering::Relaxed);
}
#[cfg(test)]
pub(crate) async fn drain_gateway_turns() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}
#[cfg(test)]
pub(crate) async fn prepare_call(
    actor: &SessionActor,
    call: ToolCallResponse,
) -> Result<PreparedToolCall, ToolLoop> {
    let mut deferred = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        actor.prepare_tool_call(call, &mut deferred),
    )
    .await
    .expect("prepare_tool_call must not hang")
    .expect("prepare_tool_call must not error")
}
#[cfg(test)]
pub(crate) fn install_permission_manager(
    actor: &mut SessionActor,
    yolo: bool,
    gateway: fuigo_acp_lib::AcpAgentGatewaySender,
) {
    use fuigo_paths::AbsPathBuf;
    use fuigo_workspace::permission::{ClientType, spawn_permission_manager};
    let cwd = AbsPathBuf::new(std::path::PathBuf::from(actor.session_info.cwd.clone()))
        .unwrap_or_else(|_| AbsPathBuf::new(crate::test_support::abs_tmp()).unwrap());
    let (handle, _ev) = spawn_permission_manager(
        actor.session_info.id.clone(),
        gateway,
        cwd,
        ClientType::Generic,
        None,
        vec![],
        vec![],
        yolo,
        None,
    );
    actor.permissions = handle;
}
#[cfg(test)]
pub(crate) fn read_file_call(id: &str) -> ToolCallResponse {
    ToolCallResponse {
        id: id.to_string(),
        kind: "function".to_string(),
        function: crate::sampling::types::ToolCallFunction::new(
            "read_file",
            serde_json::json!({ "target_file": "/tmp/permission-hook.txt" }).to_string(),
        ),
    }
}
#[cfg(test)]
pub(crate) fn search_replace_call(id: &str) -> ToolCallResponse {
    search_replace_call_at(id, "/tmp/permission-hook.txt")
}
#[cfg(test)]
pub(crate) fn search_replace_call_at(id: &str, path: &str) -> ToolCallResponse {
    ToolCallResponse {
        id: id.to_string(),
        kind: "function".to_string(),
        function: crate::sampling::types::ToolCallFunction::new(
            "search_replace",
            serde_json::json!({
                "file_path": path,
                "old_string": "a",
                "new_string": "b",
            })
            .to_string(),
        ),
    }
}
#[cfg(test)]
pub(crate) fn read_and_edit_toolset() -> Vec<fuigo_tools::registry::types::ToolConfig> {
    use fuigo_tools::registry::types::ToolConfig;
    vec![
        ToolConfig::from_id("FuigoBuild:read_file"),
        ToolConfig {
            id: "FuigoBuild:search_replace".into(),
            params: Some(
                serde_json::from_value(serde_json::json!({
                    "skip_read_before_edit": true
                }))
                .unwrap(),
            ),
            name_override: None,
            params_name_overrides: None,
            description_override: None,
            behavior_version: None,
            kind: None,
        },
    ]
}
#[cfg(test)]
pub(crate) fn pre_tool_use_spec(
    name: &str,
    matcher: Option<&str>,
    script: &str,
) -> fuigo_hooks::config::HookSpec {
    fuigo_hooks::config::HookSpec {
        name: name.into(),
        event: fuigo_hooks::event::HookEventName::PreToolUse,
        handler_type: fuigo_hooks::config::HandlerType::Command,
        configured_matcher: matcher.map(str::to_string),
        matcher: matcher.map(|m| fuigo_hooks::matcher::HookMatcher::new(m).unwrap()),
        enabled: true,
        command: Some(std::path::PathBuf::from(script)),
        command_raw: Some(script.to_string()),
        args: None,
        shell: None,
        url: None,
        url_raw: None,
        timeout_ms: 5000,
        fail_closed: false,
        source_dir: std::path::PathBuf::from("/tmp"),
        extra_env: std::collections::HashMap::new(),
        layer: fuigo_hooks::config::HookProvenance::File,
        mcp_tool: None,
        prompt: None,
        model: None,
        continue_on_block: false,
        source_file: None,
        folder: None,
    }
}
#[cfg(test)]
pub(crate) fn post_tool_use_spec(
    name: &str,
    matcher: Option<&str>,
    script: &str,
) -> fuigo_hooks::config::HookSpec {
    fuigo_hooks::config::HookSpec {
        event: fuigo_hooks::event::HookEventName::PostToolUse,
        ..pre_tool_use_spec(name, matcher, script)
    }
}
#[cfg(test)]
pub(crate) fn post_tool_use_failure_spec(
    name: &str,
    matcher: Option<&str>,
    script: &str,
) -> fuigo_hooks::config::HookSpec {
    fuigo_hooks::config::HookSpec {
        event: fuigo_hooks::event::HookEventName::PostToolUseFailure,
        ..pre_tool_use_spec(name, matcher, script)
    }
}
#[cfg(test)]
pub(crate) fn install_pre_tool_use_hooks(
    actor: &mut SessionActor,
    specs: Vec<fuigo_hooks::config::HookSpec>,
) {
    let (mut registry, _) = fuigo_hooks::discovery::load_hooks(None, None);
    registry.append_specs(specs);
    actor.hook_resolved_workspace_root = "/tmp".to_string();
    *actor.hook_registry.borrow_mut() = Some(Arc::new(registry));
}
#[cfg(test)]
pub(crate) fn activate_plan_mode(actor: &SessionActor) {
    let mut tracker = actor.plan_mode.lock();
    assert!(tracker.enter_pending());
    assert!(tracker.activate());
}
#[cfg(test)]
pub(crate) async fn tool_result_text(actor: &SessionActor, call_id: &str) -> String {
    let conversation = actor.chat_state_handle.get_conversation().await;
    conversation
        .iter()
        .rev()
        .find_map(|item| match item {
            fuigo_sampling_types::ConversationItem::ToolResult(result)
                if result.tool_call_id == call_id =>
            {
                Some(result.content.to_string())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool_result for {call_id} in {conversation:?}"))
}
#[cfg(test)]
pub(crate) fn spawn_gateway_loop(
    gateway_rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
    spawn_gateway_loop_counting_prompt_hooks(
        gateway_rx,
        Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        false,
    )
}
#[cfg(test)]
pub(crate) fn spawn_gateway_loop_counting_prompt_hooks(
    gateway_rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    permission_prompt_hooks: Arc<std::sync::atomic::AtomicUsize>,
    park_until_hook: bool,
) -> Arc<std::sync::Mutex<Vec<serde_json::Value>>> {
    use std::sync::atomic::Ordering;
    let updates: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
    let captured = updates.clone();
    let mut gateway_rx = gateway_rx;
    tokio::task::spawn_local(async move {
        while let Some(msg) = gateway_rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpClientMessage::RequestPermission(args) => {
                    let hooks = permission_prompt_hooks.clone();
                    tokio::task::spawn_local(async move {
                        if park_until_hook {
                            let start = std::time::Instant::now();
                            while hooks.load(Ordering::SeqCst) == 0 {
                                assert!(
                                    start.elapsed() < std::time::Duration::from_secs(3),
                                    "permission_prompt hook must fire before the user answers"
                                );
                                tokio::task::yield_now().await;
                            }
                        }
                        let _ = args
                            .response_tx
                            .send(Ok(acp::RequestPermissionResponse::new(
                                acp::RequestPermissionOutcome::Selected(
                                    acp::SelectedPermissionOutcome::new(
                                        acp::PermissionOptionId::new("allow-once"),
                                    ),
                                ),
                            )));
                    });
                }
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                    let params: serde_json::Value =
                        serde_json::from_str(args.request.params.get()).unwrap_or_default();
                    match args.request.method.as_ref() {
                        "fuigo/hooks/event" => {
                            if params["notificationType"] == "permission_prompt" {
                                permission_prompt_hooks.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                        "fuigo/session_notification" => {
                            captured.lock().unwrap().push(params["update"].clone());
                        }
                        _ => {}
                    }
                }
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                    let _ = args.response_tx.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    updates
}
/// Ack every gateway `SessionNotification` so a driven turn never blocks on the client.
/// Spawned on the current `LocalSet`.
pub(crate) fn drain_gateway(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) {
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            if let fuigo_acp_lib::AcpClientMessage::SessionNotification(args) = msg {
                let _ = args.response_tx.send(Ok(()));
            }
        }
    });
}
/// Answer every `FlushAndAck` persistence barrier with `Ok` so a driven turn's `persist_ack` resolves.
/// Spawned on the current `LocalSet`.
pub(crate) fn drain_persistence(mut rx: tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>) {
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            if let PersistenceMsg::FlushAndAck { respond_to } = msg {
                let _ = respond_to.send(Ok(()));
            }
        }
    });
}
/// An actor whose persistence channel answers the `FlushAndAck` barrier, so a turn driven with a `persist_ack` resolves.
/// Bare `build_actor` never acks.
#[cfg(test)]
#[allow(clippy::type_complexity)]
pub(crate) fn spawn_capturing_gateway_loop(
    gateway_rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> (
    Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) {
    let acp_updates: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
    let fuigo_updates: Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Arc::default();
    let acp_captured = acp_updates.clone();
    let fuigo_captured = fuigo_updates.clone();
    let mut gateway_rx = gateway_rx;
    tokio::task::spawn_local(async move {
        while let Some(msg) = gateway_rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                    if let Ok(v) = serde_json::to_value(&args.request) {
                        acp_captured.lock().unwrap().push(v);
                    }
                    let _ = args.response_tx.send(Ok(()));
                }
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                    if args.request.method.as_ref() == "fuigo/session_notification" {
                        let params: serde_json::Value =
                            serde_json::from_str(args.request.params.get()).unwrap_or_default();
                        fuigo_captured
                            .lock()
                            .unwrap()
                            .push(params["update"].clone());
                    }
                }
                _ => {}
            }
        }
    });
    (acp_updates, fuigo_updates)
}
#[cfg(test)]
pub(crate) async fn actor_with_persistence_drain() -> std::sync::Arc<SessionActor> {
    actor_with_persistence_drain_and_sampler(fuigo_sampler::SamplerHandle::noop()).await
}
#[cfg(test)]
pub(crate) async fn actor_with_persistence_drain_and_sampler(
    sampler: fuigo_sampler::SamplerHandle,
) -> std::sync::Arc<SessionActor> {
    let (gateway_tx, mut gateway_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    tokio::task::spawn_local(async move { while gateway_rx.recv().await.is_some() {} });
    let (persistence_tx, mut persistence_rx) =
        tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    tokio::task::spawn_local(async move {
        while let Some(msg) = persistence_rx.recv().await {
            if let PersistenceMsg::FlushAndAck { respond_to } = msg {
                let _ = respond_to.send(Ok(()));
            }
        }
    });
    let (mut actor, _) = create_test_actor_with_terminal(
        0,
        256_000,
        85,
        gateway_tx,
        persistence_tx,
        Arc::new(DummyTerminal),
    )
    .await;
    actor.sampler_handle = sampler;
    std::sync::Arc::new(actor)
}
/// Fresh per-step transient-retry state for direct `handle_sampling_failure` calls: `step_attempts` used, full turn budget, no open episode.
pub(crate) fn transient_state(step_attempts: u32, enabled: bool) -> TransientRetryState {
    TransientRetryState {
        step_attempts,
        prompt_attempts: 0,
        episode_start: None,
        enabled,
        sends_used: 0,
        output_retries: Default::default(),
        send_cap: u32::MAX,
        first_send_at: None,
    }
}

/// The prompt index from which `message` asks persistence to drop rewind snapshots (`rewind_points.jsonl`), if it does.
pub(crate) fn truncation_of(
    message: &crate::session::persistence::PersistenceMsg,
) -> Option<usize> {
    use crate::session::persistence::PersistenceMsg;
    use crate::session::storage::RewindPointsRewrite;
    match message {
        PersistenceMsg::TruncateRewindPoints { from_index } => Some(*from_index),
        PersistenceMsg::RewriteRewindPointsAndAck {
            rewrite: RewindPointsRewrite::TruncateFrom(from_index),
            ..
        } => Some(*from_index),
        _ => None,
    }
}

pub(crate) type RecordedTruncations = std::sync::Arc<std::sync::Mutex<Vec<usize>>>;

/// A persistence channel that answers what a rewind waits for (its rewind points lock and rewrite, P146) without
/// touching disk, and records every truncation the handler asks for.
pub(crate) fn answering_persistence() -> (
    tokio::sync::mpsc::UnboundedSender<crate::session::persistence::PersistenceMsg>,
    RecordedTruncations,
) {
    use crate::session::persistence::PersistenceMsg;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    let recorded = RecordedTruncations::default();
    let seen = recorded.clone();
    tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if let Some(from_index) = truncation_of(&message) {
                seen.lock().unwrap().push(from_index);
            }
            match message {
                PersistenceMsg::LockRewindPointsRewrite { gate, respond_to } if gate.start() => {
                    let _ = respond_to.send(Ok(Default::default()));
                }
                PersistenceMsg::RewriteRewindPointsAndAck {
                    gate, respond_to, ..
                } if gate.start() => {
                    let _ = respond_to.send(Ok(Default::default()));
                }
                PersistenceMsg::EndRewindPointsAndAck {
                    gate, respond_to, ..
                } if gate.start() => {
                    let _ = respond_to.send(Ok(()));
                }
                _ => {}
            }
        }
    });
    (tx, recorded)
}

use fuigo_tools::implementations::fuigo_build::task::{
    backend::ChannelBackend,
    types::{SubagentEvent, SubagentSpawnRequest, SubagentValidateTypeOutcome},
};

pub(super) async fn install_fork_skill(
    actor: &SessionActor,
) -> tokio::sync::mpsc::UnboundedReceiver<SubagentEvent> {
    let mut tools = read_and_edit_toolset();
    tools.extend(
        [
            "FuigoBuild:task",
            "FuigoBuild:get_task_output",
            "FuigoBuild:kill_task",
        ]
        .map(fuigo_tools::registry::types::ToolConfig::from_id),
    );
    *actor.agent.borrow_mut() = test_agent_with_tools(tools).await;
    seed_fork_skill(actor).await
}

pub(super) async fn seed_fork_skill(
    actor: &SessionActor,
) -> tokio::sync::mpsc::UnboundedReceiver<SubagentEvent> {
    use fuigo_tools::implementations::skills::types::SkillInfo;
    let bridge = actor.tool_bridge_handle();
    actor
        .workspace_ops
        .bind_local_session(
            &actor.session_id_string(),
            actor.tool_context.cwd.to_path_buf(),
            actor.tool_context.hunk_tracker_handle.clone(),
            bridge.toolset(),
            None,
            actor.tool_context.peer_influence.clone(),
        )
        .unwrap();
    let skill = SkillInfo {
        name: "check-files".into(),
        path: "/skills/check-files/SKILL.md".into(),
        body: Some("Inspect ${ARGUMENTS}".into()),
        context: Some("fork".into()),
        ..Default::default()
    };
    bridge
        .seed_skill_discovery(
            None,
            None,
            vec![skill],
            None,
            None,
            None,
            Default::default(),
        )
        .await;
    bridge
        .apply_pending_skill_update()
        .await
        .expect("startup skill listing");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    bridge
        .update_resource(ChannelBackend::new(tx).into_resource())
        .await;
    rx
}

pub(super) async fn next_skill_spawn(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<SubagentEvent>,
) -> SubagentSpawnRequest {
    let Some(SubagentEvent::ValidateType(validate)) = rx.recv().await else {
        panic!("expected validation")
    };
    validate
        .respond_to
        .send(SubagentValidateTypeOutcome::Ok)
        .unwrap();
    let Some(SubagentEvent::Spawn(spawn)) = rx.recv().await else {
        panic!("expected spawn")
    };
    spawn
}
