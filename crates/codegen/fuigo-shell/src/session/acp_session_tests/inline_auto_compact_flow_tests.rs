use super::support::*;
use super::*;
use crate::terminal::AsyncTerminalRunner;
use crate::terminal::runner::{TerminalError, TerminalRunRequest, TerminalRunResult};
use fuigo_paths::AbsPathBuf;
use fuigo_workspace::file_system::MockFs;
use fuigo_workspace::permission::PermissionHandle;
use tokio::sync::mpsc;
#[derive(Debug)]
struct DummyTerminal;
#[async_trait::async_trait]
impl AsyncTerminalRunner for DummyTerminal {
    async fn run(&self, _request: TerminalRunRequest) -> Result<TerminalRunResult, TerminalError> {
        Err(TerminalError::Other("dummy terminal".into()))
    }
}
/// Create a minimal SessionActor for testing auto-compact logic.
async fn create_test_actor(
    total_tokens: u64,
    context_window: u64,
    threshold_percent: u8,
    gateway_tx: mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
    persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
) -> SessionActor {
    let persistence_tx =
        crate::session::persistence::compaction_fixture_persistence(persistence_tx).await;
    let cwd = AbsPathBuf::new(crate::test_support::abs_tmp()).unwrap();
    let fs = Arc::new(MockFs::new(cwd.to_path_buf()));
    let terminal = Arc::new(DummyTerminal {});
    let (hunk_tx, _hunk_rx) = tokio::sync::mpsc::unbounded_channel();
    let hunk_tracker_handle = fuigo_hunk_tracker::HunkTrackerActor::spawn(
        "test-auto-compact".to_string(),
        cwd.to_path_buf(),
        hunk_tx,
        fuigo_hunk_tracker::TrackingMode::AgentOnly,
        tokio_util::sync::CancellationToken::new(),
    );
    let tool_context = ToolContext::new(cwd.clone(), None, None, fs, terminal, hunk_tracker_handle);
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
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    let chat_state_handle = fuigo_chat_state::ChatStateActor::spawn(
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
        Box::new(fuigo_chat_state::NullChatPersistence),
        event_tx,
        tokio_util::sync::CancellationToken::new(),
    );
    chat_state_handle.record_token_usage(total_tokens);
    SessionActor {
        held_wakes: Default::default(),
        refusal_prompt: std::sync::Arc::new(std::sync::Mutex::new(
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
            id: acp::SessionId::new("test-auto-compact"),
            cwd: cwd.as_str().to_string(),
        },
        rebuild_spec: crate::session::agent_rebuild::test_rebuild_spec_default(),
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
        permissions: PermissionHandle::allow_all(),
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
        current_prompt_mode: Arc::new(parking_lot::Mutex::new(PromptMode::Agent)),
        turn_start_prompt_mode: parking_lot::Mutex::new(PromptMode::Agent),
        turn_prompt_mode: Arc::new(parking_lot::Mutex::new(PromptMode::Agent)),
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
        event_tx: {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            tx
        },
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
        peer_admission: Default::default(),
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
        events: crate::session::events::EventTracker::new_at(std::path::Path::new("/tmp")),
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
        pending_image_strip: parking_lot::Mutex::new(std::collections::HashMap::new()),
        image_strip_rewrite_barrier: ImageStripRewriteBarrier::new(),
        sampler_handle: fuigo_sampler::SamplerHandle::noop(),
        sampling_gate: None,
        image_description_model: crate::test_support::TEST_MODEL.to_owned(),
        image_describe_cache: Arc::new(crate::session::image_describe::ImageDescribeCache::new()),
        subagent_token_records: parking_lot::Mutex::new(HashMap::new()),
        workspace_ops: fuigo_workspace::WorkspaceOps::for_test(),
        trace_config_template: std::cell::RefCell::new(None),
    }
}
#[tokio::test(flavor = "current_thread")]
async fn test_should_auto_compact_triggers_at_threshold() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(85_000, 100_000, 85, gateway_tx, persistence_tx).await;
            let result = SessionActor::should_auto_compact(
                85_000,
                std::num::NonZeroU64::new(100_000).unwrap(),
                actor.compaction.threshold(),
            );
            assert!(result.is_some(), "Should trigger at exactly 85%");
            let info = result.unwrap();
            assert_eq!(info.tokens_used, 85_000);
            assert_eq!(info.context_window, 100_000);
            assert_eq!(info.percentage, 85);
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn test_should_auto_compact_below_threshold() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(84_000, 100_000, 85, gateway_tx, persistence_tx).await;
            let result = SessionActor::should_auto_compact(
                84_000,
                std::num::NonZeroU64::new(100_000).unwrap(),
                actor.compaction.threshold(),
            );
            assert!(result.is_none(), "Should NOT trigger at 84%");
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn test_check_auto_compact_needed_uses_state() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(90_000, 100_000, 85, gateway_tx, persistence_tx).await;
            let result = actor.check_auto_compact_needed().await;
            assert!(result.is_some(), "Should trigger at 90%");
            let info = result.unwrap();
            let info = info.trigger;
            assert_eq!(info.percentage, 90);
        })
        .await;
}
/// Overriding context_window on the sampling config changes auto-compact behavior.
/// A forked session must use the new model's context window, not the source session's, or auto-compact fires at the wrong threshold.
#[tokio::test(flavor = "current_thread")]
async fn test_context_window_override_affects_auto_compact() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(86_000, 100_000, 85, gateway_tx, persistence_tx).await;
            let result = actor.check_auto_compact_needed().await;
            assert!(result.is_some(), "Should trigger at 86% of 100K window");
            if let Some(mut cfg) = actor.chat_state_handle.get_sampling_config().await {
                cfg.model = "larger-model".to_string();
                cfg.context_window = std::num::NonZeroU64::new(200_000).unwrap();
                actor.chat_state_handle.update_sampling_config(cfg);
            }
            let result = actor.check_auto_compact_needed().await;
            assert!(
                result.is_none(),
                "Should NOT trigger at 43% of 200K window after context_window override"
            );
        })
        .await;
}
/// Test the reverse direction: overriding to a smaller context window should make auto-compact trigger sooner.
#[tokio::test(flavor = "current_thread")]
async fn test_context_window_override_to_smaller_triggers_compact() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(86_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let result = actor.check_auto_compact_needed().await;
            assert!(result.is_none(), "Should NOT trigger at 43% of 200K window");
            if let Some(mut cfg) = actor.chat_state_handle.get_sampling_config().await {
                cfg.model = "smaller-model".to_string();
                cfg.context_window = std::num::NonZeroU64::new(100_000).unwrap();
                actor.chat_state_handle.update_sampling_config(cfg);
            }
            let result = actor.check_auto_compact_needed().await;
            assert!(
                result.is_some(),
                "Should trigger at 86% of 100K window after context_window override"
            );
        })
        .await;
}
/// A lower header is applied, a higher one never raises the window.
#[tokio::test(flavor = "current_thread")]
async fn test_response_header_lowers_and_never_raises() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(200_000, 500_000, 85, gateway_tx, persistence_tx).await;
            let cfg_before = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(cfg_before.context_window.get(), 500_000);
            actor
                .handle_model_metadata_update(crate::sampling::ResponseModelMetadata {
                    context_window: Some(256_000),
                    max_completion_tokens: None,
                    models_etag: None,
                })
                .await;
            let cfg_after = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(cfg_after.context_window.get(), 256_000);
            actor
                .handle_model_metadata_update(crate::sampling::ResponseModelMetadata {
                    context_window: Some(1_000_000),
                    max_completion_tokens: None,
                    models_etag: None,
                })
                .await;
            let cfg_raised = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(cfg_raised.context_window.get(), 256_000);
        })
        .await;
}
/// A session on `model` at `base_url` with a 500000 window; `row` is the session's resolved row for that
/// pair, if any.
async fn r54_actor(model: &str, base_url: &str, row: Option<u64>) -> SessionActor {
    let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
    let actor = create_test_actor(200_000, 500_000, 85, gateway_tx, persistence_tx).await;
    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    cfg.model = model.into();
    cfg.base_url = base_url.into();
    if let Some(w) = row {
        let mut entry = crate::agent::config::ModelEntry::fallback(
            model,
            &crate::agent::config::EndpointsConfig::default(),
        );
        entry.info.base_url = base_url.into();
        entry.info.context_window = std::num::NonZeroU64::new(w).unwrap();
        entry.info.window_unknown = false;
        actor.models_manager.insert_test_entry(model, entry);
        cfg.context_window = std::num::NonZeroU64::new(w).unwrap();
    }
    actor.chat_state_handle.update_sampling_config(cfg);
    actor
}

async fn r54_after_header(actor: &SessionActor, header: u64) -> u64 {
    actor
        .handle_model_metadata_update(crate::sampling::ResponseModelMetadata {
            context_window: Some(header),
            max_completion_tokens: None,
            models_etag: None,
        })
        .await;
    let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    cfg.context_window.get()
}

async fn r54_after_overflow(actor: &SessionActor, server: u64) -> u64 {
    let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    actor
        .context_window_after_overflow(&cfg, std::num::NonZeroU64::new(server).unwrap())
        .get()
}

/// An `x-grok-context-window` header never raises a Grok session (resolved at its 500000
/// snapshot limit) to 1000000; it goes through the one setter.
#[tokio::test(flavor = "current_thread")]
async fn r54_the_header_never_raises_a_window_above_its_known_limit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = r54_actor("grok-4.7", "https://api.x.ai/v1", None).await;
            assert_eq!(r54_after_header(&actor, 1_000_000).await, 500_000);
        })
        .await;
}

/// The overflow window the server reports goes through the same setter.
#[tokio::test(flavor = "current_thread")]
async fn r54_the_overflow_window_never_exceeds_its_known_limit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = r54_actor("grok-4.7", "https://api.x.ai/v1", None).await;
            assert_eq!(r54_after_overflow(&actor, 1_000_000).await, 500_000);
        })
        .await;
}

/// A session whose resolved row reports 100000 for its own pair is held there by a header or
/// an overflow window of 1000000.
#[tokio::test(flavor = "current_thread")]
async fn r54_header_and_overflow_never_exceed_the_pairs_own_report() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = r54_actor("grok-4.7", "https://api.x.ai/v1", Some(100_000)).await;
            assert_eq!(r54_after_header(&actor, 1_000_000).await, 100_000, "header");
            assert_eq!(
                r54_after_overflow(&actor, 1_000_000).await,
                100_000,
                "overflow"
            );
        })
        .await;
}
#[allow(clippy::field_reassign_with_default)]
async fn create_test_actor_with_memory(
    total_tokens: u64,
    context_window: u64,
    threshold_percent: u8,
    gateway_tx: mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
    persistence_tx: mpsc::UnboundedSender<PersistenceMsg>,
    memory_config: Option<crate::config::MemoryConfig>,
) -> SessionActor {
    let tmp = tempfile::TempDir::new().unwrap();
    let cwd_path = tmp.path().to_path_buf();
    let cwd = AbsPathBuf::new(cwd_path.clone()).unwrap();
    let fs = Arc::new(MockFs::new(cwd.to_path_buf()));
    let terminal = Arc::new(DummyTerminal {});
    let (hunk_tx, _) = tokio::sync::mpsc::unbounded_channel();
    let hunk_tracker_handle = fuigo_hunk_tracker::HunkTrackerActor::spawn(
        "test-memory".to_string(),
        cwd.to_path_buf(),
        hunk_tx,
        fuigo_hunk_tracker::TrackingMode::AgentOnly,
        tokio_util::sync::CancellationToken::new(),
    );
    let tool_context = ToolContext::new(cwd.clone(), None, None, fs, terminal, hunk_tracker_handle);
    let memory_storage = memory_config
        .as_ref()
        .filter(|mc| mc.enabled)
        .map(|_| crate::session::memory::MemoryStorage::new(&cwd_path, None));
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
    let (event_tx, _event_rx) = tokio::sync::mpsc::unbounded_channel();
    let chat_state_handle = fuigo_chat_state::ChatStateActor::spawn(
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
        Box::new(fuigo_chat_state::NullChatPersistence),
        event_tx,
        tokio_util::sync::CancellationToken::new(),
    );
    chat_state_handle.record_token_usage(total_tokens);
    std::mem::forget(tmp);
    let memory_initial_injection_config = memory_config
        .as_ref()
        .map_or_else(Default::default, |mc| mc.initial_injection.clone());
    SessionActor {
        held_wakes: Default::default(),
        refusal_prompt: std::sync::Arc::new(std::sync::Mutex::new(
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
            id: acp::SessionId::new("test-memory"),
            cwd: cwd.as_str().to_string(),
        },
        rebuild_spec: crate::session::agent_rebuild::test_rebuild_spec_default(),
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
        permissions: PermissionHandle::allow_all(),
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
            flush_config: memory_config
                .as_ref()
                .map_or_else(Default::default, |mc| mc.flush.clone()),
            is_flushing: std::sync::atomic::AtomicBool::new(false),
            last_flush_compaction: std::sync::atomic::AtomicU64::new(0),
            storage: std::cell::RefCell::new(memory_storage),
            save_on_end: true,
            backend_params: None,
            initial_injection_config: memory_initial_injection_config,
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
        idle_flush_timeout: memory_config
            .as_ref()
            .and_then(|mc| mc.flush.idle_timeout_secs)
            .map(std::time::Duration::from_secs),
        dream_check_timeout: memory_config
            .as_ref()
            .filter(|mc| mc.dream.enabled)
            .and_then(|mc| mc.dream.check_interval_secs)
            .filter(|&s| s > 0)
            .map(std::time::Duration::from_secs),
        last_idle_flush_conversation_len: std::sync::atomic::AtomicUsize::new(0),
        event_tx: {
            let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
            tx
        },
        buffering_settings: None,
        client_identifier: None,
        origin_client: None,
        feedback_manager: Arc::new(FeedbackManager::local_only("test-memory")),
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
        peer_admission: Default::default(),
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
        events: crate::session::events::EventTracker::new_at(std::path::Path::new("/tmp")),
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
        pending_image_strip: parking_lot::Mutex::new(std::collections::HashMap::new()),
        image_strip_rewrite_barrier: ImageStripRewriteBarrier::new(),
        sampler_handle: fuigo_sampler::SamplerHandle::noop(),
        sampling_gate: None,
        image_description_model: crate::test_support::TEST_MODEL.to_owned(),
        image_describe_cache: Arc::new(crate::session::image_describe::ImageDescribeCache::new()),
        subagent_token_records: parking_lot::Mutex::new(HashMap::new()),
        workspace_ops: fuigo_workspace::WorkspaceOps::for_test(),
        trace_config_template: std::cell::RefCell::new(None),
    }
}
/// Unit test of the `compare_exchange` pattern `run_memory_flush` uses to prevent concurrent flushes.
/// Exercises the acquire/reject/release/re-acquire cycle on a standalone `AtomicBool`.
/// A full `SessionActor` would need a sampling client and a persistence channel.
#[test]
fn test_is_flushing_compare_exchange_prevents_double_entry() {
    let is_flushing = std::sync::atomic::AtomicBool::new(false);
    assert!(
        is_flushing
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok(),
        "first compare_exchange should succeed"
    );
    assert!(
        is_flushing
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_err(),
        "second compare_exchange should fail — flush already in progress"
    );
    is_flushing.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(
        is_flushing
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok(),
        "should succeed after release"
    );
}
#[tokio::test(flavor = "current_thread")]
#[allow(clippy::field_reassign_with_default)]
async fn test_dream_check_timeout_from_config() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel();
            let (persistence_tx, _) = mpsc::unbounded_channel();
            let mut config = crate::config::MemoryConfig::default();
            config.enabled = true;
            config.dream.enabled = true;
            config.dream.check_interval_secs = Some(600);
            let actor = create_test_actor_with_memory(
                50_000,
                100_000,
                85,
                gateway_tx.clone(),
                persistence_tx,
                Some(config),
            )
            .await;
            assert_eq!(
                actor.dream_check_timeout,
                Some(std::time::Duration::from_secs(600))
            );
            let (persistence_tx2, _) = mpsc::unbounded_channel();
            let mut config2 = crate::config::MemoryConfig::default();
            config2.enabled = true;
            config2.dream.enabled = true;
            config2.dream.check_interval_secs = None;
            let actor2 = create_test_actor_with_memory(
                50_000,
                100_000,
                85,
                gateway_tx.clone(),
                persistence_tx2,
                Some(config2),
            )
            .await;
            assert_eq!(actor2.dream_check_timeout, None);
            let (persistence_tx3, _) = mpsc::unbounded_channel();
            let mut config3 = crate::config::MemoryConfig::default();
            config3.enabled = true;
            config3.dream.enabled = false;
            config3.dream.check_interval_secs = Some(600);
            let actor3 = create_test_actor_with_memory(
                50_000,
                100_000,
                85,
                gateway_tx.clone(),
                persistence_tx3,
                Some(config3),
            )
            .await;
            assert_eq!(actor3.dream_check_timeout, None);
            let (persistence_tx4, _) = mpsc::unbounded_channel();
            let mut config4 = crate::config::MemoryConfig::default();
            config4.enabled = true;
            config4.dream.enabled = true;
            config4.dream.check_interval_secs = Some(0);
            let actor4 = create_test_actor_with_memory(
                50_000,
                100_000,
                85,
                gateway_tx,
                persistence_tx4,
                Some(config4),
            )
            .await;
            assert_eq!(actor4.dream_check_timeout, None);
        })
        .await;
}
/// Verify that `last_idle_flush_conversation_len` is reset after compaction shrinks the conversation.
/// Without the reset the interval flush guard (`current_len > last_len`) stays false.
/// The compacted conversation is shorter than the stored pre-compaction length.
#[tokio::test(flavor = "current_thread")]
#[allow(clippy::field_reassign_with_default)]
async fn test_idle_flush_conversation_len_reset_after_compaction() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel();
            let (persistence_tx, _) = mpsc::unbounded_channel();
            let mut config = crate::config::MemoryConfig::default();
            config.enabled = true;
            config.flush.idle_timeout_secs = Some(60);
            let actor = create_test_actor_with_memory(
                50_000,
                100_000,
                85,
                gateway_tx,
                persistence_tx,
                Some(config),
            )
            .await;
            for _ in 0..80 {
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("hello".to_string()));
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            actor
                .last_idle_flush_conversation_len
                .store(80, std::sync::atomic::Ordering::Relaxed);
            {
                let current_len = actor.chat_state_handle.get_conversation_len().await;
                let last_len = actor
                    .last_idle_flush_conversation_len
                    .load(std::sync::atomic::Ordering::Relaxed);
                assert_eq!(current_len, 80);
                assert!(
                    current_len <= last_len,
                    "guard should block: no new messages"
                );
            }
            {
                let compacted = vec![ConversationItem::user("compacted summary".to_string())];
                let new_len = compacted.len();
                actor
                    .chat_state_handle
                    .replace_conversation_for_compaction(compacted);
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                actor
                    .last_idle_flush_conversation_len
                    .store(new_len, std::sync::atomic::Ordering::Relaxed);
            }
            {
                actor
                    .chat_state_handle
                    .push_user_message(ConversationItem::user("new message".to_string()));
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let current_len = actor.chat_state_handle.get_conversation_len().await;
                let last_len = actor
                    .last_idle_flush_conversation_len
                    .load(std::sync::atomic::Ordering::Relaxed);
                assert_eq!(current_len, 2, "summary + new message");
                assert_eq!(last_len, 1, "reset to post-compaction length");
                assert!(
                    current_len > last_len,
                    "guard should allow flush after compaction + new message"
                );
            }
        })
        .await;
}
fn api_error_with_context_window(context_window: u64) -> fuigo_sampler::SamplingErrorInfo {
    fuigo_sampler::SamplingErrorInfo {
        kind: fuigo_sampler::SamplingErrorKind::Api,
        status_code: Some(400),
        message: "prompt is too long".into(),
        is_retryable: false,
        retry_after_secs: None,
        should_retry: None,
        error_code: None,
        upstream_state: None,
        upstream_type: None,
        upstream_details: Default::default(),
        model_metadata: Some(crate::sampling::ResponseModelMetadata {
            context_window: Some(context_window),
            max_completion_tokens: None,
            models_etag: None,
        }),
        empty_response_context: None,
        doom_loop_triggers: None,
        doom_loop_aborted_at_chunk: None,
        credential: fuigo_sampling_types::SentCredential::Unknown,
    }
}
/// Primary scenario: remote settings shrinks the context window mid-session.
/// The shell's last-known token count (214K) exceeds the new limit (200K), so should_compact_on_error must return true and the session can recover.
#[tokio::test(flavor = "current_thread")]
async fn test_compact_on_error_triggers_when_tokens_exceed_new_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(214_000, 1_000_000, 85, gateway_tx, persistence_tx).await;
            let err = api_error_with_context_window(200_000);
            assert!(actor.should_compact_on_error(&err).await);
        })
        .await;
}
/// When tracked tokens are within the new limit, the error was not a context overflow, so do not compact.
#[tokio::test(flavor = "current_thread")]
async fn test_compact_on_error_no_trigger_when_tokens_within_new_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(150_000, 1_000_000, 85, gateway_tx, persistence_tx).await;
            let err = api_error_with_context_window(200_000);
            assert!(!actor.should_compact_on_error(&err).await);
        })
        .await;
}
/// If the proxy hasn't been updated yet, model_metadata is None, and the check must be a no-op for backwards compatibility.
#[tokio::test(flavor = "current_thread")]
async fn test_compact_on_error_noop_without_model_metadata() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(500_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let err = fuigo_sampler::SamplingErrorInfo {
                kind: fuigo_sampler::SamplingErrorKind::Api,
                status_code: Some(400),
                message: "prompt is too long".into(),
                is_retryable: false,
                retry_after_secs: None,
                should_retry: None,
                error_code: None,
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
                model_metadata: None,
                empty_response_context: None,
                doom_loop_triggers: None,
                doom_loop_aborted_at_chunk: None,
                credential: fuigo_sampling_types::SentCredential::Unknown,
            };
            assert!(!actor.should_compact_on_error(&err).await);
        })
        .await;
}
/// A fresh session emits `x-compactions-remaining: 1`; once the chat-state reflects a compaction, the next reconstructed config emits `0`.
#[tokio::test(flavor = "current_thread")]
async fn compactions_remaining_header_flips_after_compaction() {
    use fuigo_sampling_types::CompactionsRemaining;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _g) = mpsc::unbounded_channel();
            let (persistence_tx, _p) = mpsc::unbounded_channel();
            let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
            actor
                .compactions_remaining
                .set(Some(CompactionsRemaining::Dynamic(true)));
            assert_eq!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compactions-remaining")
                    .cloned()
                    .as_deref(),
                Some("1"),
                "fresh session emits x-compactions-remaining: 1"
            );
            actor.chat_state_handle.record_compaction_at(0);
            assert_eq!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compactions-remaining")
                    .cloned()
                    .as_deref(),
                Some("0"),
                "after a compaction the header flips to 0"
            );
        })
        .await;
}
/// `Fixed(n)` sends the constant `n` and never flips: the header stays the same across a compaction, unlike the dynamic variant's 1 to 0.
#[tokio::test(flavor = "current_thread")]
async fn compactions_remaining_fixed_does_not_flip_after_compaction() {
    use fuigo_sampling_types::CompactionsRemaining;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _g) = mpsc::unbounded_channel();
            let (persistence_tx, _p) = mpsc::unbounded_channel();
            let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
            actor
                .compactions_remaining
                .set(Some(CompactionsRemaining::Fixed(1)));
            assert_eq!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compactions-remaining")
                    .cloned()
                    .as_deref(),
                Some("1"),
                "fixed constant emits x-compactions-remaining: 1 on a fresh session"
            );
            actor.chat_state_handle.record_compaction_at(0);
            assert_eq!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compactions-remaining")
                    .cloned()
                    .as_deref(),
                Some("1"),
                "fixed constant stays 1 after a compaction (does not flip)"
            );
        })
        .await;
}
/// With the calculated form enabled, a fresh session emits `x-compaction-at = context_window * threshold_percent / 100`.
/// Once the chat-state reflects a compaction, the next reconstructed config drops the header.
#[tokio::test(flavor = "current_thread")]
async fn compaction_at_tokens_header_flips_after_compaction() {
    use fuigo_sampling_types::CompactionAtTokens;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _g) = mpsc::unbounded_channel();
            let (persistence_tx, _p) = mpsc::unbounded_channel();
            let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
            actor
                .compaction_at_tokens
                .set(Some(CompactionAtTokens::Enabled(true)));
            assert_eq!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compaction-at")
                    .cloned()
                    .as_deref(),
                Some("217600"),
                "fresh session emits the calculated x-compaction-at"
            );
            actor.chat_state_handle.record_compaction_at(0);
            assert!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compaction-at")
                    .is_none(),
                "after a compaction the x-compaction-at header is dropped"
            );
        })
        .await;
}
/// `Fixed(n)` sends the exact constant; the default (`None`) never emits the header.
#[tokio::test(flavor = "current_thread")]
async fn compaction_at_tokens_fixed_and_disabled() {
    use fuigo_sampling_types::CompactionAtTokens;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _g) = mpsc::unbounded_channel();
            let (persistence_tx, _p) = mpsc::unbounded_channel();
            let actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
            assert!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compaction-at")
                    .is_none(),
                "header is not sent when disabled (None) by default"
            );
            actor
                .compaction_at_tokens
                .set(Some(CompactionAtTokens::Fixed(367_000)));
            assert_eq!(
                actor
                    .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                    .await
                    .extra_headers
                    .get("x-compaction-at")
                    .cloned()
                    .as_deref(),
                Some("367000"),
                "fixed override sends the exact constant"
            );
        })
        .await;
}

/// A window the user set (`window_user`) is never moved by the header or the idle refresh; only a confirmed overflow lowers it.
#[tokio::test(flavor = "current_thread")]
async fn r48_a_user_window_is_never_moved_by_a_runtime_report() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = r54_actor("user-model", "https://gw.example.com/v1", Some(300_000)).await;
            let mut entry = actor.models_manager.models()["user-model"].clone();
            entry.info.window_user = true;
            actor.models_manager.insert_test_entry("user-model", entry);
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            let w = |n| std::num::NonZeroU64::new(n).unwrap();
            assert_eq!(actor.runtime_window(&cfg, w(1_000_000)).get(), 300_000);
            assert_eq!(actor.runtime_window(&cfg, w(100_000)).get(), 300_000);
            assert_eq!(r54_after_header(&actor, 1_000_000).await, 300_000);
            // an overflow is a hard fact: it lowers even a user's window
            assert_eq!(r54_after_overflow(&actor, 100_000).await, 100_000);
        })
        .await;
}

/// R-48 (idle refresh): a refreshed catalog that reports 1000000 or 100000 for a user's 300000 row leaves the window at 300000.
#[tokio::test(flavor = "current_thread")]
async fn r48_the_idle_refresh_never_moves_a_user_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = resolved_actor(
                r#"
                [model.user-model]
                model = "user-model"
                base_url = "https://gw.example.com/v1"
                context_window = 300000
                "#,
                "user-model",
            )
            .await;
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            for report in [1_000_000, 100_000] {
                actor.apply_refreshed_metadata(&cfg, std::num::NonZeroU64::new(report), None);
                let after = actor.chat_state_handle.get_sampling_config().await.unwrap();
                assert_eq!(after.context_window.get(), 300_000);
            }
        })
        .await;
}

fn nz(n: u64) -> std::num::NonZeroU64 {
    std::num::NonZeroU64::new(n).unwrap()
}

/// A Grok session at 500000 that gets a 100000 header drops to 100000.
#[tokio::test(flavor = "current_thread")]
async fn r64_a_lower_header_is_applied_to_a_non_user_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = r54_actor("grok-4.7", "https://api.x.ai/v1", None).await;
            assert_eq!(r54_after_header(&actor, 100_000).await, 100_000);
            assert_eq!(r54_after_header(&actor, 400_000).await, 100_000);
        })
        .await;
}

/// The idle refresh never raises a non-user row resolved at 100000.
#[tokio::test(flavor = "current_thread")]
async fn r64_the_idle_refresh_never_raises_a_non_user_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = r54_actor("grok-4.7", "https://api.x.ai/v1", Some(100_000)).await;
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            actor.apply_refreshed_metadata(&cfg, Some(nz(1_000_000)), None);
            let after = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(after.context_window.get(), 100_000);
            actor.apply_refreshed_metadata(&cfg, Some(nz(50_000)), None);
            let lowered = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(lowered.context_window.get(), 50_000);
        })
        .await;
}

/// An overflow report never raises a non-user window.
#[tokio::test(flavor = "current_thread")]
async fn r64_an_overflow_never_raises_a_non_user_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = r54_actor("some-model", "https://gw.example.com/v1", None).await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.context_window = nz(100_000);
            actor.chat_state_handle.update_sampling_config(cfg.clone());
            assert_eq!(
                actor.context_window_after_overflow(&cfg, nz(300_000)),
                nz(100_000)
            );
            assert_eq!(
                actor.context_window_after_overflow(&cfg, nz(60_000)),
                nz(60_000)
            );
        })
        .await;
}

/// A variant inherits its parent's limits: `flux-standard` (a `flux-auto` effort) stays at the 129024 floor
/// whatever a header or refresh reports.
#[tokio::test(flavor = "current_thread")]
async fn r64_a_variant_inherits_its_parents_router_floor() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _events, _gateway) = resolved_actor_ex(
                r#"
                [model.flux-auto]
                model = "flux-auto"
                base_url = "https://gw.example.com/v1"
                variants = [{ effort = "medium", model_id = "flux-standard" }]
                [model.flux-standard]
                model = "flux-standard"
                base_url = "https://gw.example.com/v1"
                "#,
                "flux-standard",
                200_000,
            )
            .await;
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(cfg.context_window, nz(129_024));
            assert_eq!(actor.runtime_window(&cfg, nz(1_000_000)), nz(129_024));
            assert_eq!(r54_after_header(&actor, 1_000_000).await, 129_024);
        })
        .await;
}

/// A provider overflow is a hard fact, so it lowers even a user's window for this session, with one warning
/// naming both numbers; the row (and so the config) is untouched, and a header never touches the user window.
#[tokio::test(flavor = "current_thread")]
async fn r64_an_overflow_lowers_a_user_window_for_the_session_with_one_warning() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut event_rx, _gateway_rx) = resolved_actor_ex(
                r#"
                [model.user-model]
                model = "user-model"
                base_url = "https://gw.example.com/v1"
                context_window = 1000000
                "#,
                "user-model",
                200_000,
            )
            .await;
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(r54_after_header(&actor, 272_000).await, 1_000_000);
            let lowered = actor.overflow_window(&cfg, nz(272_000)).await;
            assert_eq!(lowered, nz(272_000));
            let mut again = cfg.clone();
            again.context_window = lowered;
            assert_eq!(
                actor.overflow_window(&again, nz(272_000)).await,
                nz(272_000)
            );
            let first = actor.overflow_warning(&cfg, lowered).expect("the lowering warns");
            assert_eq!(
                first,
                "context_window 1000000 is above what user-model accepted; using 272000 for this session."
            );
            assert_eq!(actor.overflow_warning(&again, lowered), None);
            // what the session emitted: exactly one chunk carries the warning
            let mut sent = 0;
            while let Ok(event) = event_rx.try_recv() {
                if format!("{event:?}").contains("is above what user-model accepted") {
                    sent += 1;
                }
            }
            assert_eq!(sent, 1, "exactly one warning reaches the client");
            assert_eq!(
                actor.models_manager.models()["user-model"]
                    .info
                    .context_window,
                nz(1_000_000)
            );
        })
        .await;
}

/// Resolves `toml_src` through the real `resolve_model_list` and puts every resolved row into a real session
/// that starts on `session_row`, with `estimate` tokens staged.
async fn resolved_actor_ex(
    toml_src: &str,
    session_row: &str,
    estimate: u64,
) -> (
    SessionActor,
    mpsc::UnboundedReceiver<SessionEvent>,
    mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) {
    let raw: toml::Value = toml::from_str(toml_src).unwrap();
    let cfg = crate::agent::config::Config::new_from_toml_cfg(&raw).expect("config parses");
    let resolved = crate::agent::config::resolve_model_list(&cfg, None);
    let (gateway_tx, gateway_rx) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
    let (actor, event_rx) =
        create_test_actor_ex(estimate, 500_000, 85, gateway_tx, persistence_tx).await;
    let row = resolved[session_row].clone();
    for (id, entry) in resolved {
        actor.models_manager.insert_test_entry(id, entry);
    }
    let mut scfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    scfg.model = row.info.model.clone();
    scfg.base_url = row.info.base_url.clone();
    scfg.context_window = row.info.context_window;
    actor.chat_state_handle.update_sampling_config(scfg);
    (actor, event_rx, gateway_rx)
}

async fn resolved_actor(toml_src: &str, session_row: &str) -> SessionActor {
    resolved_actor_ex(toml_src, session_row, 200_000).await.0
}

/// Two user rows name one wire model and endpoint (1000000 and 300000). The session on the larger row
/// keeps its own window through a header and an idle refresh; the smaller row never leaks in.
#[tokio::test(flavor = "current_thread")]
async fn r67_two_user_rows_on_one_pair_keep_the_active_sessions_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let actor = resolved_actor(
                r#"
                [model.big]
                model = "alias-model"
                base_url = "https://gw.example.com/v1"
                context_window = 1000000
                [model.small]
                model = "alias-model"
                base_url = "https://gw.example.com/v1"
                context_window = 300000
                "#,
                "big",
            )
            .await;
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(cfg.context_window, nz(1_000_000));
            assert_eq!(actor.runtime_window(&cfg, nz(500_000)), nz(1_000_000));
            assert_eq!(r54_after_header(&actor, 500_000).await, 1_000_000);
            actor.apply_refreshed_metadata(&cfg, Some(nz(2_000_000)), None);
            let after = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert_eq!(after.context_window, nz(1_000_000));
        })
        .await;
}

/// A generic 400 that carries a smaller window header and a larger token estimate is not a confirmed
/// overflow, so it leaves a user's window alone; a context-length error lowers it.
#[tokio::test(flavor = "current_thread")]
async fn r67_only_a_confirmed_overflow_lowers_a_user_window() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _events, _gateway) = resolved_actor_ex(
                r#"
                [model.user-model]
                model = "user-model"
                base_url = "https://gw.example.com/v1"
                context_window = 1000000
                "#,
                "user-model",
                214_000,
            )
            .await;
            let actor = std::sync::Arc::new(actor);
            let window = || async {
                actor
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap()
                    .context_window
            };
            let mut generic = api_error_with_context_window(200_000);
            generic.message = "bad request".into();
            // the real error arm, with 214000 estimated tokens against the 200000 header
            let _ = actor
                .handle_sampling_failure(
                    generic,
                    0,
                    transient_state(0, false),
                    false,
                    TurnParkState::Fresh,
                )
                .await;
            assert_eq!(
                window().await,
                nz(1_000_000),
                "a generic 400 never lowers a user window"
            );
            let confirmed = api_error_with_context_window(200_000);
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            let _ = actor
                .lower_compaction_window(&confirmed, 200_000, cfg)
                .await;
            assert_eq!(window().await, nz(200_000));
        })
        .await;
}

/// A non-user session that shares its pair with a user row still takes a lower header; only a session whose
/// own row is the user's keeps its window.
#[tokio::test(flavor = "current_thread")]
async fn r68_a_non_user_session_sharing_a_pair_with_a_user_row_takes_a_lower_header() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _events, _gateway) = resolved_actor_ex(
                r#"
                [model.plain]
                model = "grok-4.7"
                base_url = "https://api.x.ai/v1"
                [model.pinned]
                model = "grok-4.7"
                base_url = "https://api.x.ai/v1"
                context_window = 1000000
                "#,
                "plain",
                200_000,
            )
            .await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.context_window = nz(500_000);
            actor.chat_state_handle.update_sampling_config(cfg);
            assert_eq!(r54_after_header(&actor, 272_000).await, 272_000);
        })
        .await;
}

/// A live effort change to a tier with its own window (Flux Auto's reasoning tier) resizes the session, a later
/// header keeps that tier's window, and a change back returns to the parent row's window.
#[tokio::test(flavor = "current_thread")]
async fn an_effort_change_to_a_tier_with_its_own_window_resizes_the_session() {
    use crate::agent::config::{EndpointsConfig, ModelEntry, ModelVariant};
    use fuigo_sampling_types::ReasoningEffort;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let base = "https://gw.example.com/v1";
            let actor = std::sync::Arc::new(r54_actor("flux-auto", base, None).await);
            let mut entry = ModelEntry::fallback("flux-auto", &EndpointsConfig::default());
            entry.info.base_url = base.into();
            entry.info.context_window = nz(129_024);
            entry.info.window_unknown = false;
            entry.info.supports_reasoning_effort = true;
            entry.info.variants = vec![
                ModelVariant {
                    effort: ReasoningEffort::Medium,
                    model_id: "flux-standard".into(),
                    context_window: None,
                },
                ModelVariant {
                    effort: ReasoningEffort::High,
                    model_id: "flux-reasoning".into(),
                    context_window: Some(nz(500_000)),
                },
            ];
            actor.models_manager.insert_test_entry("flux-auto", entry);
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.context_window = nz(129_024);
            actor.chat_state_handle.update_sampling_config(cfg);
            let now = || async {
                let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
                (cfg.model, cfg.context_window.get())
            };
            actor
                .handle_set_reasoning_effort(ReasoningEffort::High, false, String::new())
                .await
                .unwrap();
            assert_eq!(now().await, ("flux-reasoning".to_owned(), 500_000));
            assert_eq!(r54_after_header(&actor, 1_000_000).await, 500_000);
            actor
                .handle_set_reasoning_effort(ReasoningEffort::Medium, false, String::new())
                .await
                .unwrap();
            assert_eq!(now().await, ("flux-standard".to_owned(), 129_024));
        })
        .await;
}
