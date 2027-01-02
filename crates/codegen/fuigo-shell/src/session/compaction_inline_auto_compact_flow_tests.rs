use super::super::support::*;
use super::super::*;
use super::{AutoCompactTriggerInfo, SuppressReason};
use crate::session::acp_session::McpReminderMode;
use crate::terminal::AsyncTerminalRunner;
use crate::terminal::runner::{TerminalError, TerminalRunRequest, TerminalRunResult};
use fuigo_paths::AbsPathBuf;
use fuigo_workspace::file_system::MockFs;
use fuigo_workspace::permission::PermissionHandle;
use std::sync::OnceLock;
use std::sync::atomic::Ordering::Relaxed;
use tokio::sync::mpsc;
#[derive(Debug)]
struct DummyTerminal;
#[async_trait::async_trait]
impl AsyncTerminalRunner for DummyTerminal {
    async fn run(&self, _request: TerminalRunRequest) -> Result<TerminalRunResult, TerminalError> {
        Err(TerminalError::Other("dummy terminal".into()))
    }
}
#[tokio::test(flavor = "current_thread")]
async fn fork_reload_second_compaction_preserves_authority() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::execution_state::{Execution, TokenLimits};
    use crate::session::fork::{ForkSessionRequest, fork_session};
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
    use fuigo_sampling_types::{ExecutionAdmission, RequestPurpose};

    fn persistence(
        info: crate::session::info::Info,
    ) -> (
        mpsc::UnboundedSender<PersistenceMsg>,
        tokio::task::JoinHandle<()>,
    ) {
        let dir = crate::session::persistence::session_dir(&info);
        let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            while let Some(message) = rx.recv().await {
                match message {
                    PersistenceMsg::CommitCompactionAndAck {
                        checkpoint,
                        activation,
                        cancel,
                        respond_to,
                        ..
                    } => {
                        use fuigo_chat_state::commands::CompactionCommitError;
                        let result = async {
                            if cancel.is_cancelled() {
                                return Err(CompactionCommitError::NotCommitted(
                                    std::io::Error::other("cancelled"),
                                ));
                            }
                            storage
                                .write_compaction_checkpoint(&info, &checkpoint)
                                .await
                                .map_err(CompactionCommitError::NotCommitted)?;
                            storage
                                .append_update_durable_commit_aware(&info, &activation)
                                .await
                                .map_err(|error| match error {
                                    crate::session::storage::AppendUpdateError::NotCommitted(e) => {
                                        CompactionCommitError::NotCommitted(e)
                                    }
                                    crate::session::storage::AppendUpdateError::Committed(e) => {
                                        CompactionCommitError::Committed(e)
                                    }
                                })?;
                            Ok(())
                        }
                        .await;
                        let _ = respond_to.send(result);
                    }
                    PersistenceMsg::ExecutionState {
                        mutation,
                        respond_to,
                    } => {
                        let _ = respond_to
                            .send(crate::session::execution_state::apply(&dir, mutation).await);
                    }
                    _ => panic!("unexpected persistence message in bounded fixture"),
                }
            }
        });
        (tx, task)
    }

    tokio::task::LocalSet::new()
        .run_until(async {
            for release in [false, true] {
                let (gateway, _gateway_rx) = mpsc::unbounded_channel();
                let (unused, _unused_rx) = mpsc::unbounded_channel();
                let mut actor = create_test_actor(0, 200_000, 80, gateway, unused).await;
                actor.session_info.id = acp::SessionId::new(uuid::Uuid::new_v4().to_string());
                actor.max_turns = Some(3); // Canonical host policy, never taken from a summary.
                let original_info = actor.session_info.clone();
                let storage = JsonlStorageAdapter::new();
                storage
                    .init_session(
                        &original_info,
                        crate::session::persistence::default_model_id(),
                    )
                    .await
                    .unwrap();
                let (tx, writer) = persistence(original_info.clone());
                actor.notifications.persistence_tx = tx;
                let full = vec![
                    ConversationItem::system("canonical instructions"),
                    ConversationItem::user("inherited: preserve original files"),
                    ConversationItem::assistant("understood"),
                    ConversationItem::user("current task"),
                ];
                let mut snapshot = actor.chat_state_handle.snapshot().await.unwrap();
                snapshot.conversation = full.clone();
                actor.chat_state_handle.restore_snapshot(snapshot);
                let config = serde_json::to_value(
                    actor.chat_state_handle.get_sampling_config().await.unwrap(),
                )
                .unwrap();
                let permission = actor.permissions.is_yolo_mode();
                let mut settings = actor.compaction_sampling_snapshot().await.unwrap();
                settings.key.window = if release { 1 } else { 200_000 };
                let (projection, released) = actor.resolve_forked_compacted_history(
                    &full,
                    vec![
                        ConversationItem::system("canonical instructions"),
                        ConversationItem::user("summary"),
                    ],
                    3,
                    100,
                    &settings,
                    &[],
                    None,
                );
                assert_eq!(released, release);
                let (epoch, _, _) = actor.chat_state_handle.compaction_snapshot().await.unwrap();
                actor
                    .persist_compaction_checkpoint(
                        projection.clone(),
                        epoch,
                        1,
                        None,
                        None,
                        false,
                        tokio_util::sync::CancellationToken::new(),
                        if release { 0 } else { 3 },
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    serde_json::to_value(actor.chat_state_handle.get_conversation().await).unwrap(),
                    serde_json::to_value(&projection).unwrap()
                );

                let fork_id = uuid::Uuid::new_v4().to_string();
                fork_session(
                    ForkSessionRequest {
                        source_session_id: original_info.id.to_string(),
                        source_cwd: original_info.cwd.clone(),
                        new_cwd: original_info.cwd.clone(),
                        new_session_id: Some(fork_id.clone()),
                        ..Default::default()
                    },
                    "fixture-agent",
                    None,
                )
                .await
                .unwrap();
                let mut fork_info = original_info.clone();
                fork_info.id = acp::SessionId::new(fork_id.clone());
                let fork_dir = crate::session::persistence::session_dir(&fork_info);
                let reload = crate::session::helpers::replay::replay_to_prompt(
                    &fork_dir.join("updates.jsonl"),
                    &fork_dir,
                    usize::MAX,
                )
                .unwrap();
                assert_eq!(
                    serde_json::to_value(&reload.conversation).unwrap(),
                    serde_json::to_value(&projection).unwrap()
                );
                let (fork_tx, fork_writer) = persistence(fork_info.clone());
                actor.notifications.persistence_tx = fork_tx.clone();
                writer.await.unwrap();
                actor.session_info = fork_info;
                let mut snapshot = actor.chat_state_handle.snapshot().await.unwrap();
                snapshot.conversation = reload.conversation;
                actor.chat_state_handle.restore_snapshot(snapshot);

                let execution = Execution::open(
                    &fork_tx,
                    &fork_id,
                    "goal",
                    "turn1",
                    4,
                    None,
                    Some(2),
                    TokenLimits::default(),
                    None,
                )
                .await
                .unwrap();
                let attempt = uuid::Uuid::new_v4().to_string();
                execution
                    .admit(RequestPurpose::Work, attempt.clone())
                    .await
                    .unwrap();
                execution
                    .settle(attempt, Some(Default::default()))
                    .await
                    .unwrap();
                let before = execution.snapshot().await.unwrap();
                let full = actor.chat_state_handle.get_conversation().await;
                let summary = vec![
                    ConversationItem::system("canonical instructions"),
                    ConversationItem::user("second summary"),
                ];
                let (second, _) = if release {
                    (summary, true)
                } else {
                    actor.resolve_forked_compacted_history(
                        &full,
                        summary,
                        3,
                        100,
                        &settings,
                        &[],
                        None,
                    )
                };
                let (epoch, _, _) = actor.chat_state_handle.compaction_snapshot().await.unwrap();
                actor
                    .persist_compaction_checkpoint(
                        second.clone(),
                        epoch,
                        2,
                        None,
                        None,
                        false,
                        tokio_util::sync::CancellationToken::new(),
                        if release { 0 } else { 3 },
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                let live = actor.chat_state_handle.get_conversation().await;
                let reload = crate::session::helpers::replay::replay_to_prompt(
                    &fork_dir.join("updates.jsonl"),
                    &fork_dir,
                    usize::MAX,
                )
                .unwrap();
                assert_eq!(
                    serde_json::to_value(&live).unwrap(),
                    serde_json::to_value(&second).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(&reload.conversation).unwrap(),
                    serde_json::to_value(&live).unwrap()
                );
                assert_eq!(
                    serde_json::to_value(
                        actor.chat_state_handle.get_sampling_config().await.unwrap()
                    )
                    .unwrap(),
                    config
                );
                assert_eq!(actor.permissions.is_yolo_mode(), permission);
                assert_eq!(actor.max_turns, Some(3));
                execution.release(&fork_id);
                let resumed = Execution::open(
                    &fork_tx,
                    &fork_id,
                    "goal",
                    "turn2",
                    99,
                    None,
                    Some(99),
                    TokenLimits::default(),
                    None,
                )
                .await
                .unwrap();
                let after = resumed.snapshot().await.unwrap();
                assert_eq!(
                    (
                        after.execution_id,
                        after.calls,
                        after.max_calls,
                        after.max_tool_rounds
                    ),
                    (before.execution_id, 1, 4, Some(2))
                );
                resumed.release(&fork_id);
                drop(actor);
                drop(fork_tx);
                fork_writer.await.unwrap();
                std::fs::remove_dir_all(crate::session::persistence::session_dir(&original_info))
                    .unwrap();
                std::fs::remove_dir_all(fork_dir).unwrap();
            }
        })
        .await;
}

pub(in crate::session::acp_session) async fn await_fixture_observations(actor: &SessionActor) {
    let (respond_to, acknowledgment) = tokio::sync::oneshot::channel();
    actor
        .notifications
        .persistence_tx
        .send(PersistenceMsg::FlushAndAck { respond_to })
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), acknowledgment)
        .await
        .expect("fixture observation barrier timed out")
        .expect("fixture bridge closed")
        .expect("fixture barrier failed");
}

pub(in crate::session::acp_session) async fn create_test_actor(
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
    let (chat_event_tx, _chat_event_rx) = tokio::sync::mpsc::unbounded_channel();
    let (event_tx, _event_rx) =
        tokio::sync::mpsc::unbounded_channel::<crate::session::replay_events::SessionEvent>();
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
        chat_event_tx,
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
        unattributed_background_usage: std::sync::atomic::AtomicBool::new(false),
        turn_thought_text_emitted: std::sync::atomic::AtomicBool::new(false),
        unaccepted_output: Default::default(),
        session_info: SessionInfo {
            id: acp::SessionId::new("test-auto-compact"),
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
        permissions: PermissionHandle::allow_all(),
        tool_context,
        deny_read_globs: Vec::new(),
        mcp_state: Arc::new(TokioMutex::new(McpState::new(vec![]))),
        mcp_strategy: std::cell::Cell::new(McpInitStrategy::Blocking),
        delivery_tools: std::cell::RefCell::new(Vec::new()),
        attach_non_interactive: std::rc::Rc::new(std::cell::Cell::new(false)),
        commands_on_client: false,
        chat_state_handle,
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
        inference_idle_timeout: std::time::Duration::from_secs(300),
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
        streaming_turn_capture: parking_lot::Mutex::new(
            crate::session::acp_session::StreamingTurnCapture::default(),
        ),
        turn_stream_drained: parking_lot::Mutex::new(std::collections::HashMap::new()),
        pending_image_strip: parking_lot::Mutex::new(std::collections::HashMap::new()),
        image_strip_rewrite_barrier: ImageStripRewriteBarrier::new(),
        sampler_handle: fuigo_sampler::SamplerHandle::noop(),
        sampling_gate: None,
        rebuild_spec: crate::session::agent_rebuild::test_rebuild_spec_default(),
        image_description_model: crate::test_support::TEST_MODEL.to_owned(),
        image_describe_cache: Arc::new(crate::session::image_describe::ImageDescribeCache::new()),
        subagent_token_records: parking_lot::Mutex::new(std::collections::HashMap::new()),
        workspace_ops: fuigo_workspace::WorkspaceOps::for_test(),
        trace_config_template: std::cell::RefCell::new(None),
    }
}
/// Suppression gates both AUTO paths; the reset scope depends on the reason.
/// `other` clears next turn, `credit_block` holds until a successful model call, `size` is sticky until a full reset (success/rewind/model switch).
#[tokio::test(flavor = "current_thread")]
async fn suppression_gates_and_reset_is_reason_scoped() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{SUPPRESS_NONE, SUPPRESS_TURN, SUPPRESS_UNTIL_SUCCESS};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let err = api_error_with_context_window(200_000);
            assert!(actor.check_auto_compact_needed().await.is_some());
            assert!(actor.should_compact_on_error(&err).await);
            actor
                .suppress_auto_compaction(SuppressReason::Other, "", 1_000, 200_000)
                .await;
            assert!(actor.check_auto_compact_needed().await.is_none());
            assert!(!actor.should_compact_on_error(&err).await);
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(actor.check_auto_compact_needed().await.is_some());
            actor
                .suppress_auto_compaction(SuppressReason::CreditBlock, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_UNTIL_SUCCESS
            );
            assert!(actor.check_auto_compact_needed().await.is_none());
            assert!(!actor.should_compact_on_error(&err).await);
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(
                actor.check_auto_compact_needed().await.is_none(),
                "credit-block suppression must survive the per-turn reset"
            );
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_UNTIL_SUCCESS,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(actor.check_auto_compact_needed().await.is_some());
            actor
                .suppress_auto_compaction(SuppressReason::Size, "", 1_000, 200_000)
                .await;
            assert!(actor.check_auto_compact_needed().await.is_none());
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(
                actor.check_auto_compact_needed().await.is_none(),
                "sticky suppression must survive the per-turn reset"
            );
            actor
                .compaction
                .auto_compact_suppressed
                .store(SUPPRESS_NONE, Relaxed);
            assert!(actor.check_auto_compact_needed().await.is_some());
        })
        .await;
}
/// The background two-pass prefire is an AUTO trigger: suppression must gate
/// it (else it silently re-sends the doomed request) and resets re-enable it.
#[tokio::test(flavor = "current_thread")]
async fn suppression_gates_prefire_two_pass() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{SUPPRESS_NONE, SUPPRESS_TURN};
    use std::sync::atomic::Ordering::Relaxed;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await;
            assert!(actor.should_prefire_two_pass().await);
            actor
                .suppress_auto_compaction(SuppressReason::Size, "", 1_000, 200_000)
                .await;
            assert!(
                !actor.should_prefire_two_pass().await,
                "suppressed prefire must not fire"
            );
            actor
                .compaction
                .auto_compact_suppressed
                .store(SUPPRESS_NONE, Relaxed);
            assert!(actor.should_prefire_two_pass().await);
            actor
                .suppress_auto_compaction(SuppressReason::Other, "", 1_000, 200_000)
                .await;
            assert!(!actor.should_prefire_two_pass().await);
            let _ = actor.compaction.auto_compact_suppressed.compare_exchange(
                SUPPRESS_TURN,
                SUPPRESS_NONE,
                Relaxed,
                Relaxed,
            );
            assert!(actor.should_prefire_two_pass().await);
        })
        .await;
}
/// A model switch clears suppression the switch (or the fresh budget-driven
/// trigger) can resolve — sticky size/schema and a stale per-turn `other` — so
/// the gates re-evaluate against the new window. Account-state credit/auth is
/// covered by `model_switch_keeps_account_state_suppression`.
#[tokio::test(flavor = "current_thread")]
async fn model_switch_clears_sticky_suppression() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            for reason in [SuppressReason::Size, SuppressReason::Other] {
                actor
                    .suppress_auto_compaction(reason, "", 1_000, 200_000)
                    .await;
                assert_ne!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    SUPPRESS_NONE,
                    "{reason:?} should set suppression"
                );
                actor.compaction.previous_model.set(Some(PreviousModelInfo {
                    model_slug: "old-small-model".to_string(),
                    context_window: 100_000,
                }));
                actor
                    .maybe_compact_on_model_switch()
                    .await
                    .expect("non-auth model-switch path must not abort");
                assert_eq!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    SUPPRESS_NONE,
                    "model switch must clear {reason:?} suppression so the gates re-evaluate"
                );
            }
        })
        .await;
}
/// Model switch must not clear credit/auth suppress or compact under it.
#[tokio::test(flavor = "current_thread")]
async fn model_switch_keeps_account_state_suppression() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{
        PreviousModelInfo, SUPPRESS_AUTH, SUPPRESS_UNTIL_SUCCESS,
    };
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            for (reason, expected) in [
                (SuppressReason::CreditBlock, SUPPRESS_UNTIL_SUCCESS),
                (SuppressReason::Auth, SUPPRESS_AUTH),
            ] {
                actor
                    .suppress_auto_compaction(reason, "", 1_000, 200_000)
                    .await;
                assert_eq!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    expected,
                    "{reason:?} suppress state"
                );
                actor.compaction.previous_model.set(Some(PreviousModelInfo {
                    model_slug: "old-big-model".to_string(),
                    context_window: 400_000,
                }));
                actor
                    .maybe_compact_on_model_switch()
                    .await
                    .expect("suppressed model-switch path must not abort");
                assert_eq!(
                    actor.compaction.auto_compact_suppressed.load(Relaxed),
                    expected,
                    "model switch must NOT clear {reason:?} suppression"
                );
                actor
                    .compaction
                    .auto_compact_suppressed
                    .store(crate::session::compaction_config::SUPPRESS_NONE, Relaxed);
            }
        })
        .await;
}
/// Auth suppress clears on credential recovery, not on a model 200.
#[tokio::test(flavor = "current_thread")]
async fn auth_suppress_clears_on_credential_recovery() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{SUPPRESS_AUTH, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor
                .suppress_auto_compaction(SuppressReason::Auth, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            assert!(actor.check_auto_compact_needed().await.is_none());
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE
            );
            assert!(actor.check_auto_compact_needed().await.is_some());
        })
        .await;
}
/// Auth recovery must not clear credit suppress.
#[tokio::test(flavor = "current_thread")]
async fn clear_auth_suppress_leaves_credit_suppress() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::SUPPRESS_UNTIL_SUCCESS;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor
                .suppress_auto_compaction(SuppressReason::CreditBlock, "", 1_000, 200_000)
                .await;
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_UNTIL_SUCCESS,
                "credential recovery must not clear a credit-block suppress"
            );
        })
        .await;
}
/// After /login, clearing auth suppress must re-enable pre-sampling compact before the next sample.
/// This ordering broke when prepare_sampler ran after the gate.
#[tokio::test(flavor = "current_thread")]
async fn clear_auth_suppress_rearms_pre_sampling_compact_gate() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::SUPPRESS_AUTH;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor
                .suppress_auto_compaction(SuppressReason::Auth, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            assert!(
                actor.check_auto_compact_needed().await.is_none(),
                "auth suppress must block pre-sampling compact"
            );
            actor.clear_auth_compact_suppression();
            assert!(
                actor.check_auto_compact_needed().await.is_some(),
                "after credential recovery, pre-sampling compact must re-arm"
            );
        })
        .await;
}
#[test]
fn is_auth_compact_error_classifies_401_messages() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let auth =
        acp::Error::internal_error().data("compact failed: API error (status 401 Unauthorized)");
    assert!(SessionActor::is_auth_compact_error(&auth));
    let credit = acp::Error::internal_error().data("compact failed: out of credits");
    assert!(!SessionActor::is_auth_compact_error(&credit));
    let size = acp::Error::internal_error()
        .data("compact failed: The prompt is too long for this model's context window.");
    assert!(!SessionActor::is_auth_compact_error(&size));
}
#[tokio::test(flavor = "current_thread")]
async fn surface_compact_auth_failure_emits_reauthable_retry_state() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
    use crate::session::storage::SessionUpdate;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let err = acp::Error::internal_error()
                .data("compact failed: API error (status 401 Unauthorized)");
            let out = actor.surface_compact_auth_failure(err).await;
            assert_eq!(out.code, acp::Error::auth_required().code);
            let mut saw_retry_auth = false;
            await_fixture_observations(&actor).await;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Fuigo(notif)) = msg
                    && let FuigoSessionUpdate::RetryState(
                        crate::extensions::notification::RetryState::Failed {
                            error_type,
                            message,
                            ..
                        },
                    ) = &notif.update
                {
                    assert_eq!(error_type, "auth");
                    assert!(
                        message.contains("Unauthorized (401)") || message.contains("401"),
                        "message={message}"
                    );
                    saw_retry_auth = true;
                }
            }
            assert!(
                saw_retry_auth,
                "expected RetryState::Failed auth notification"
            );
        })
        .await;
}
/// The suppression notification text is tailored to the failure reason; the unclassified `Other` bucket carries the normalized real error.
#[test]
fn suppression_notification_message_is_reason_specific() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let msg = SessionActor::suppress_notification_message;
    let detail = "compact failed: API error (status 500 Internal Server Error)";
    assert_eq!(
        msg(SuppressReason::CreditBlock, detail),
        "out of credits or over your spending limit. Add credits and retry."
    );
    assert_eq!(
        msg(SuppressReason::Auth, detail),
        "authentication problem — re-authenticate using /login and retry."
    );
    assert_eq!(
        msg(SuppressReason::Size, detail),
        "this conversation is too large to compact."
    );
    assert_eq!(
        msg(SuppressReason::Schema, detail),
        "this conversation can't be summarized."
    );
    assert_eq!(
        msg(SuppressReason::Other, detail),
        "it'll retry on the next turn, or start a new session using /new.\n\
         API error (status 500 Internal Server Error)"
    );
    assert_eq!(
        msg(SuppressReason::Other, ""),
        "it'll retry on the next turn, or start a new session using /new."
    );
    assert_eq!(
        msg(SuppressReason::Other, " \n\t "),
        "it'll retry on the next turn, or start a new session using /new."
    );
    let long_detail = format!("compact failed: {}", "x".repeat(600));
    let truncated = msg(SuppressReason::Other, &long_detail);
    let (headline, detail_line) = truncated.split_once('\n').expect("two-line composition");
    assert_eq!(
        headline,
        "it'll retry on the next turn, or start a new session using /new."
    );
    assert!(
        detail_line.starts_with('x'),
        "detail line starts with the capped detail (no indent): {detail_line}"
    );
    assert!(
        !detail_line.contains(&"x".repeat(400)),
        "detail must be truncated: {} chars",
        detail_line.len()
    );
    assert!(
        detail_line.ends_with('…'),
        "truncation marker: {detail_line}"
    );
}
/// The suppress transition emits one `AutoCompactFailed` carrying exactly the composed, scrubbed message.
#[tokio::test(flavor = "current_thread")]
async fn suppression_emits_composed_notification() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await;
            let (service, replacement) = crate::sampling::error::SERVICE_NAME_REWRITES[0];
            let detail = format!("compact failed: {service}: upstream timeout");
            actor
                .suppress_auto_compaction(SuppressReason::Other, &detail, 1_000, 200_000)
                .await;
            let mut text = None;
            await_fixture_observations(&actor).await;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Fuigo(notif)) =
                    msg
                    && let crate::extensions::notification::SessionUpdate::AutoCompactFailed {
                        error,
                    } = &notif.update
                {
                    text = Some(error.clone());
                }
            }
            let text = text.expect("expected an AutoCompactFailed notification");
            assert_eq!(
                text,
                SessionActor::suppress_notification_message(SuppressReason::Other, &detail)
            );
            assert!(
                !text.contains(service),
                "service names must never reach the notification: {text}"
            );
            assert!(
                text.contains(&format!("{replacement}: upstream timeout")),
                "scrubbed detail must survive: {text}"
            );
        })
        .await;
}
async fn spawn_deterministic_400_server() -> String {
    spawn_status_body_server(
        400,
        r#"{"error":{"type":"invalid_request_error","message":"bad schema"}}"#,
    )
    .await
}
async fn spawn_deterministic_401_server() -> String {
    spawn_status_body_server(
        401,
        r#"{"error":{"type":"authentication_error","message":"Unauthorized (401)"}}"#,
    )
    .await
}
async fn spawn_transient_500_server() -> String {
    spawn_status_body_server(
        500,
        r#"{"error":{"type":"internal_error","message":"upstream exploded"}}"#,
    )
    .await
}
async fn spawn_status_body_server(status: u16, body: &'static str) -> String {
    spawn_capturing_status_body_server(status, body).await.0
}
/// Like [`spawn_status_body_server`] but also captures each request body (in
/// arrival order), for tests that assert how many attempts a flow made and
/// what each attempt sent.
async fn spawn_capturing_status_body_server(
    status: u16,
    body: &'static str,
) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let status_line = match status {
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        413 => "413 Payload Too Large",
        500 => "500 Internal Server Error",
        other => panic!("add status line for {other}"),
    };
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&captured);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let sink = Arc::clone(&sink);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut raw = Vec::new();
                let mut buf = [0u8; 8192];
                let request_body = loop {
                    match stream.read(&mut buf).await {
                        Ok(0) | Err(_) => break String::new(),
                        Ok(n) => raw.extend_from_slice(&buf[..n]),
                    }
                    if let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers =
                            String::from_utf8_lossy(&raw[..header_end]).to_ascii_lowercase();
                        let content_length: usize = headers
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        let body_start = header_end + 4;
                        if raw.len() >= body_start + content_length {
                            break String::from_utf8_lossy(
                                &raw[body_start..body_start + content_length],
                            )
                            .into_owned();
                        }
                    }
                };
                sink.lock().unwrap().push(request_body);
                let resp = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), captured)
}
fn switch_target_config(model: &str, base_url: String) -> fuigo_sampler::SamplerConfig {
    fuigo_sampler::SamplerConfig {
        api_key: Some("test-key".to_string()),
        base_url,
        model: model.to_string(),
        context_window: 256_000,
        api_backend: crate::sampling::ApiBackend::Responses,
        ..Default::default()
    }
}
/// A family switch compacts with the new model over the lossy view: the request must contain nothing but plain `{role, content}` text messages.
#[tokio::test(flavor = "current_thread")]
async fn family_switch_compacts_lossy_with_new_model() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::Reasoning(fuigo_sampling_types::rs::ReasoningItem {
                    id: "tco_res-uuid_call-uuid-0".to_string(),
                    summary: vec![],
                    content: None,
                    encrypted_content: Some("tco_SEALEDCIPHERTEXT".to_string()),
                    status: None,
                }),
                ConversationItem::assistant_tool_calls(vec![fuigo_sampling_types::ToolCall {
                    id: std::sync::Arc::<str>::from("call_fuigo_minted_id"),
                    name: "run_terminal_command".to_string(),
                    arguments: std::sync::Arc::<str>::from(r#"{"command":"ls"}"#),
                }]),
                ConversationItem::ToolResult(fuigo_sampling_types::ToolResultItem {
                    rejected_image_parts: Vec::new(),
                    screen: None,
                    tool_call_id: "call_fuigo_minted_id".to_string(),
                    content: std::sync::Arc::<str>::from("file listing"),
                    images: Vec::new(),
                }),
                ConversationItem::assistant("done"),
            ]);
            let server = fuigo_test_support::MockInferenceServer::start()
                .await
                .expect("mock inference server");
            actor
                .handle_set_session_model(
                    switch_target_config("new-model", server.url()),
                    false,
                    true,
                    false,
                    true,
                    85.into(),
                    Default::default(),
                    None,
                    None,
                )
                .await
                .expect("compact failure is log-only; the switch must succeed");
            let requests = server.requests();
            assert!(
                !requests.is_empty(),
                "family switch must fire a compaction sample"
            );
            let body = requests[0].body.as_ref().unwrap();
            assert_eq!(
                body["model"], "new-model",
                "summarizer must be the NEW model"
            );
            for message in body["input"].as_array().unwrap() {
                let keys: Vec<&String> = message.as_object().unwrap().keys().collect();
                assert!(
                    keys.iter()
                        .all(|k| *k == "type" || *k == "role" || *k == "content"),
                    "lossy view must send plain text messages, got keys {keys:?} in {message}"
                );
                assert_eq!(message["type"], "message", "non-message item: {message}");
                assert!(
                    message["content"].is_string(),
                    "non-text content in {message}"
                );
            }
        })
        .await;
}
/// 401 auto-compact: SUPPRESS_AUTH and a reauthable RetryState (abort for /login).
#[tokio::test(flavor = "current_thread")]
async fn e2e_auto_compact_401_suppresses_auth_and_surfaces_reauth() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
    use crate::session::compaction_config::SUPPRESS_AUTH;
    use crate::session::storage::SessionUpdate;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_401_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::assistant("hi"),
                ConversationItem::user("compact me"),
            ]);
            let err = actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        idle: false,
                    },
                    false,
                )
                .await
                .expect_err("401 mock must fail auto-compact");
            assert!(
                SessionActor::is_auth_compact_error(&err),
                "401 compact failure must classify as auth: {err:?}"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH,
                "auth compact failure must use SUPPRESS_AUTH (cleared on re-login)"
            );
            let surfaced = actor.surface_compact_auth_failure(err).await;
            assert_eq!(surfaced.code, acp::Error::auth_required().code);
            let mut saw_retry_auth = false;
            let mut saw_auto_failed = false;
            await_fixture_observations(&actor).await;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Fuigo(notif)) = msg {
                    match &notif.update {
                        FuigoSessionUpdate::RetryState(
                            crate::extensions::notification::RetryState::Failed {
                                error_type,
                                message,
                                ..
                            },
                        ) => {
                            assert_eq!(error_type, "auth");
                            assert!(
                                message.contains("Unauthorized") || message.contains("401"),
                                "message={message}"
                            );
                            saw_retry_auth = true;
                        }
                        FuigoSessionUpdate::AutoCompactFailed { error } => {
                            assert!(
                                error.contains("/login") || error.contains("authentication"),
                                "auto-failed={error}"
                            );
                            saw_auto_failed = true;
                        }
                        _ => {}
                    }
                }
            }
            assert!(saw_auto_failed, "expected AutoCompactFailed notification");
            assert!(
                saw_retry_auth,
                "expected RetryState::Failed auth so pager can stash + reauth"
            );
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                crate::session::compaction_config::SUPPRESS_NONE
            );
        })
        .await;
}
/// A 413 with a GENERIC body must walk the whole input ladder — verbatim →
/// verbatim_fitted → lossy, one request per stage — and only then suppress
/// as sticky `size`, with the "too large to compact" notification.
#[tokio::test(flavor = "current_thread")]
async fn e2e_auto_compact_413_steps_ladder_then_sticky_size_suppress() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
    use crate::session::compaction_config::SUPPRESS_STICKY;
    use crate::session::storage::SessionUpdate;
    use std::sync::atomic::Ordering::Relaxed;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let (base_url, requests) = spawn_capturing_status_body_server(
                413,
                r#"{"error":{"type":"request_error","message":"Request failed."}}"#,
            )
            .await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::assistant_tool_calls(vec![fuigo_sampling_types::ToolCall {
                    id: std::sync::Arc::<str>::from("call_1"),
                    name: "run_terminal_command".to_string(),
                    arguments: std::sync::Arc::<str>::from(r#"{"command":"ls"}"#),
                }]),
                ConversationItem::ToolResult(fuigo_sampling_types::ToolResultItem {
                    rejected_image_parts: Vec::new(),
                    screen: None,
                    tool_call_id: "call_1".to_string(),
                    content: std::sync::Arc::<str>::from("file listing"),
                    images: Vec::new(),
                }),
                ConversationItem::assistant("hi"),
                ConversationItem::user("one long message ".repeat(1_500)),
            ]);
            actor.chat_state_handle.record_token_usage(180_000);
            actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        idle: false,
                    },
                    false,
                )
                .await
                .expect_err("413 mock must fail auto-compact");
            let bodies = requests.lock().unwrap().clone();
            assert_eq!(
                bodies.len(),
                3,
                "413 must step the input ladder exactly once per stage"
            );
            assert!(!bodies[0].is_empty(), "server must capture request bodies");
            // Far below the window, so only the refusal says that it is too large.
            let sizes: Vec<_> = bodies.iter().map(|b| b.len()).collect();
            assert!(
                sizes[1] < sizes[0] - 8_000 && sizes[2] < sizes[1] - 4_000,
                "every step must be clearly smaller than what was refused: {sizes:?}"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_STICKY,
                "ladder exhaustion on 413 must suppress as sticky size, not per-turn other"
            );
            let mut saw_size_notification = false;
            await_fixture_observations(&actor).await;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Fuigo(notif)) = msg
                    && let FuigoSessionUpdate::AutoCompactFailed { error } = &notif.update
                {
                    assert!(
                        error.contains("too large to compact"),
                        "413 exhaustion must surface the size notification, got: {error}"
                    );
                    saw_size_notification = true;
                }
            }
            assert!(
                saw_size_notification,
                "expected the size AutoCompactFailed notification"
            );
        })
        .await;
}
/// Model-switch compact 401 must surface reauth (same path as pre-sampling).
#[tokio::test(flavor = "current_thread")]
async fn e2e_model_switch_compact_401_surfaces_reauth() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_AUTH};
    use crate::session::storage::SessionUpdate;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_401_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
                ConversationItem::assistant("hi"),
                ConversationItem::user("compact me"),
            ]);
            actor.chat_state_handle.record_token_usage(214_000);
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            let err = actor
                .maybe_compact_on_model_switch()
                .await
                .expect_err("model-switch 401 compact must abort for reauth");
            assert_eq!(err.code, acp::Error::auth_required().code);
            assert!(
                SessionActor::is_auth_compact_error(&err)
                    || err.message.to_ascii_lowercase().contains("unauthorized")
                    || format!("{err:?}").contains("401"),
                "surfaced error should be reauthable auth: {err:?}"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH,
                "auth compact failure must use SUPPRESS_AUTH"
            );
            let mut saw_retry_auth = false;
            await_fixture_observations(&actor).await;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(SessionUpdate::Fuigo(notif)) = msg
                    && let FuigoSessionUpdate::RetryState(
                        crate::extensions::notification::RetryState::Failed {
                            error_type,
                            message,
                            ..
                        },
                    ) = &notif.update
                {
                    assert_eq!(error_type, "auth");
                    assert!(
                        message.contains("Unauthorized") || message.contains("401"),
                        "message={message}"
                    );
                    saw_retry_auth = true;
                }
            }
            assert!(
                saw_retry_auth,
                "expected RetryState::Failed auth so pager can stash + reauth"
            );
        })
        .await;
}
/// Non-auth model-switch compact failures stay log-only (turn continues).
#[tokio::test(flavor = "current_thread")]
async fn e2e_model_switch_compact_non_auth_failure_does_not_abort() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_400_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            actor.chat_state_handle.record_token_usage(214_000);
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            actor
                .maybe_compact_on_model_switch()
                .await
                .expect("non-auth model-switch compact failure must not abort the turn");
            assert_ne!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "schema/other compact failure must suppress after attempt"
            );
        })
        .await;
}
/// After clearing auth suppress, a switch to a smaller window can re-evaluate and compact.
#[tokio::test(flavor = "current_thread")]
async fn clear_auth_suppress_allows_model_switch_compact_reeval() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{PreviousModelInfo, SUPPRESS_AUTH, SUPPRESS_NONE};
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await);
            actor
                .suppress_auto_compaction(SuppressReason::Auth, "", 1_000, 200_000)
                .await;
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            actor
                .maybe_compact_on_model_switch()
                .await
                .expect("suppressed switch must not abort");
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_AUTH
            );
            actor.clear_auth_compact_suppression();
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE
            );
            actor.compaction.previous_model.set(Some(PreviousModelInfo {
                model_slug: "old-big-model".to_string(),
                context_window: 400_000,
            }));
            let base_url = spawn_deterministic_400_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            actor.chat_state_handle.record_token_usage(214_000);
            actor
                .maybe_compact_on_model_switch()
                .await
                .expect("post-clear switch compact re-eval must not abort on non-auth");
            assert_ne!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "post-clear switch must re-evaluate and attempt compact"
            );
        })
        .await;
}
/// A deterministic failure suppresses auto-compaction only on the AUTO path, never for a bare manual `/compact`.
#[tokio::test(flavor = "current_thread")]
async fn bare_manual_compact_failure_does_not_suppress_auto() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::SUPPRESS_NONE;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_deterministic_400_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            let result = actor.run_compact(None).await;
            let err = result.expect_err("mock 400 must fail the compaction");
            assert_eq!(
                crate::session::helpers::session_compact::compact_error_kind(&err),
                Some(crate::session::helpers::session_compact::CompactErrorKind::Failed),
                "manual failures must carry the typed failure kind"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "manual /compact (even without args) must never set auto-compact suppression"
            );
            let result = actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        idle: false,
                    },
                    false,
                )
                .await;
            assert!(result.is_err(), "mock 400 must fail the compaction");
            assert_ne!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "the same deterministic failure on the AUTO path must suppress"
            );
        })
        .await;
}
/// A transient failure (500, retries exhausted) on the AUTO path notifies with guidance and the normalized error.
/// The test takes ~6s: real retry delays run.
#[tokio::test(flavor = "current_thread")]
async fn transient_auto_compact_failure_notifies_with_real_error() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::SUPPRESS_NONE;
    use std::sync::atomic::Ordering::Relaxed;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let base_url = spawn_transient_500_server().await;
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = base_url;
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user("hello"),
            ]);
            let result = actor
                .run_compact_only(
                    AutoCompactTriggerInfo {
                        tokens_used: 180_000,
                        context_window: 200_000,
                        percentage: 90,
                        idle: false,
                    },
                    false,
                )
                .await;
            assert!(result.is_err(), "mock 500 must fail the compaction");
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "a transient failure must not suppress auto-compaction"
            );
            let mut error_text = None;
            await_fixture_observations(&actor).await;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Fuigo(notif)) =
                    msg
                    && let crate::extensions::notification::SessionUpdate::AutoCompactFailed {
                        error,
                    } = &notif.update
                {
                    error_text = Some(error.clone());
                }
            }
            let error_text = error_text.expect("transient failure must emit AutoCompactFailed");
            let (headline, detail_line) = error_text
                .split_once('\n')
                .expect("guidance + detail composition");
            assert_eq!(
                headline,
                "it'll retry on the next turn, or start a new session using /new."
            );
            assert!(
                detail_line.contains("500"),
                "must surface the upstream status: {detail_line}"
            );
            assert!(
                !detail_line
                    .to_ascii_lowercase()
                    .starts_with("compact failed:"),
                "internal prefix must be stripped: {detail_line}"
            );
        })
        .await;
}
/// A successful compaction lets failed-server announcements fire again.
/// The failure reminder was dropped with the compacted context (unlike connected servers, which the compaction context carries).
/// So the announced episodes clear and the MCP reminder goes dirty for a re-announcement at the next injection.
#[tokio::test(flavor = "current_thread")]
async fn compaction_rearms_failed_server_announcements() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use fuigo_test_support::MockInferenceServer;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
            let server = MockInferenceServer::start().await.unwrap();
            server.set_response("Summary of prior work. ".repeat(30));
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = server.url();
            actor.chat_state_handle.update_sampling_config(cfg);
            let filler = "x".repeat(8_000);
            actor.chat_state_handle.replace_conversation(vec![
                ConversationItem::system("sys"),
                ConversationItem::user(format!("u0 {filler}")),
                ConversationItem::assistant(format!("a0 {filler}")),
                ConversationItem::user("final query"),
            ]);
            actor
                .mcp_announcements
                .lock()
                .failed
                .insert("dead".to_string(), Default::default());
            actor
                .mcp_reminder_dirty
                .store(false, std::sync::atomic::Ordering::Relaxed);
            let result = actor.run_compact(None).await;
            assert!(result.is_ok(), "compaction should succeed: {result:?}");
            assert!(
                actor.mcp_announcements.lock().failed.is_empty(),
                "compaction must re-arm failed-server announcements"
            );
            assert!(
                actor
                    .mcp_reminder_dirty
                    .load(std::sync::atomic::Ordering::Relaxed),
                "compaction must mark the MCP reminder dirty"
            );
        })
        .await;
}
/// A forked session whose whole-transcript inherited prefix alone exceeds the auto-compact threshold releases the prefix on compaction.
/// That lets the conversation actually shrink below the threshold.
/// The release stays sticky across further compactions (no unbounded compaction loop).
#[tokio::test(flavor = "current_thread")]
async fn forked_prefix_released_under_pressure_and_stays_released() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::SUPPRESS_NONE;
    use fuigo_test_support::MockInferenceServer;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let filler = "x".repeat(8_000);
            let mut conv = vec![ConversationItem::system("small system prompt")];
            for i in 0..9 {
                conv.push(ConversationItem::user(format!("u{i} {filler}")));
                conv.push(ConversationItem::assistant(format!("a{i} {filler}")));
            }
            conv.push(ConversationItem::user("final query"));
            let prefix_len = conv.len();
            let mut actor = create_test_actor(0, 40_000, 80, gateway_tx, persistence_tx).await;
            actor.startup_hints.inherited_prefix_len = Some(prefix_len);
            let actor = Arc::new(actor);
            let server = MockInferenceServer::start().await.unwrap();
            server.set_response("Summary of prior work. ".repeat(30));
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = server.url();
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(conv);
            let threshold_tokens = 40_000u64 * 80 / 100;
            let before = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                before > threshold_tokens,
                "seed must exceed threshold: {before} <= {threshold_tokens}"
            );
            let trigger = actor
                .check_auto_compact_needed()
                .await
                .expect("over threshold");
            let result = actor.run_auto_compaction(trigger, false).await;
            assert!(result.is_ok(), "compaction should succeed: {result:?}");
            assert!(
                actor.compaction.prefix_released.load(Relaxed),
                "prefix must be released under pressure"
            );
            let after = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                after < threshold_tokens,
                "released history must drop below threshold: {after} >= {threshold_tokens}"
            );
            assert!(
                actor.chat_state_handle.get_conversation_len().await < prefix_len,
                "conversation must shrink below the pinned prefix floor"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_NONE,
                "a smaller history is validated by the request estimator immediately"
            );
            let result = actor.run_compact(None).await;
            assert!(
                result.is_ok(),
                "second compaction should succeed: {result:?}"
            );
            assert!(
                actor.compaction.prefix_released.load(Relaxed),
                "release must stay sticky across compactions"
            );
            let after2 = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                after2 < threshold_tokens,
                "sticky release must keep the session under threshold: {after2}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn compaction_validation_requires_estimated_pressure_reduction() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::{SUPPRESS_NONE, SUPPRESS_STICKY};
    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(90_000, 100_000, 85, gateway, persistence).await;
            let settings = actor.compaction_sampling_snapshot().await.unwrap();
            let state = || actor.compaction.auto_compact_suppressed.load(Relaxed);
            for (estimate, expected) in [
                (91_000, SUPPRESS_STICKY),
                (86_000, SUPPRESS_STICKY),
                (40_000, SUPPRESS_NONE),
            ] {
                actor.clear_sticky_compaction_suppression();
                actor.validate_compaction(&settings, 90_000, estimate);
                assert_eq!(state(), expected);
            }
            actor.clear_sticky_compaction_suppression();
            actor.validate_compaction(&settings, 40_000, 40_000);
            assert_eq!(
                state(),
                SUPPRESS_STICKY,
                "unchanged pressure must suppress even below threshold"
            );
            actor.set_compaction_threshold(100_000, 95.into());
            actor.compaction_pressure().await.unwrap();
            assert_eq!(
                state(),
                SUPPRESS_NONE,
                "a threshold change rearms compaction"
            );
        })
        .await;
}
/// The pathological case: even the released (summarized) history exceeds the threshold because the system prompt alone is over budget.
/// A forked session then sets sticky suppression instead of clearing it, WITHOUT a user-facing failure event.
/// So AUTO is not immediately re-enabled while the compaction itself still reports success.
#[tokio::test(flavor = "current_thread")]
async fn forked_release_still_over_threshold_suppresses_auto() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::compaction_config::SUPPRESS_STICKY;
    use fuigo_test_support::MockInferenceServer;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let huge_system = "s".repeat(150_000);
            let conv = vec![
                ConversationItem::system(huge_system),
                ConversationItem::user("q"),
                ConversationItem::assistant("a"),
                ConversationItem::user("final query"),
            ];
            let prefix_len = conv.len();
            let mut actor = create_test_actor(0, 40_000, 80, gateway_tx, persistence_tx).await;
            actor.startup_hints.inherited_prefix_len = Some(prefix_len);
            let actor = Arc::new(actor);
            let server = MockInferenceServer::start().await.unwrap();
            server.set_response("Summary. ".repeat(70));
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = server.url();
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.chat_state_handle.replace_conversation(conv);
            let threshold_tokens = 40_000u64 * 80 / 100;
            let before = actor.chat_state_handle.get_total_tokens().await;
            assert!(
                before > threshold_tokens,
                "seed must exceed threshold: {before}"
            );
            let trigger = actor.check_auto_compact_needed().await.expect("over threshold");
            let result = actor.run_auto_compaction(trigger, false).await;
            assert!(result.is_ok(), "compaction should succeed: {result:?}");
            assert!(
                actor.compaction.prefix_released.load(Relaxed),
                "prefix must be released under pressure"
            );
            assert_eq!(
                actor.compaction.auto_compact_suppressed.load(Relaxed),
                SUPPRESS_STICKY,
                "an over-threshold released history must set sticky suppression"
            );
            let mut saw_failure = false;
            while let Ok(msg) = persistence_rx.try_recv() {
                if let PersistenceMsg::Update(crate::session::storage::SessionUpdate::Fuigo(notif)) =
                    msg
                    && matches!(
                        &notif.update,
                        crate::extensions::notification::SessionUpdate::AutoCompactFailed { .. }
                    )
                {
                    saw_failure = true;
                }
            }
            assert!(
                !saw_failure,
                "successful compaction must not emit AutoCompactFailed"
            );
            actor.run_compact(None).await.unwrap();
            assert!(!actor.compaction.is_suppressed(), "manual compaction clears suppression");
        })
        .await;
}
/// The cancel error carries the typed kind AND still extracts to the plain cancel text for text-only consumers (old pagers, log sinks).
#[test]
fn cancelled_error_is_typed_and_extracts_to_cancel_text() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::helpers::session_compact::{COMPACT_CANCELLED_MSG, CompactFailure};
    use crate::session::helpers::session_compact::{CompactErrorKind, compact_error_kind};
    let err = CompactFailure::cancelled_error();
    assert_eq!(compact_error_kind(&err), Some(CompactErrorKind::Cancelled));
    assert_eq!(
        crate::sampling::error::acp_error_message(&err),
        COMPACT_CANCELLED_MSG
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(&crate::sampling::error::acp_error_message(&err)),
        COMPACT_CANCELLED_MSG
    );
}
/// Raw producer input is scrubbed, single-lined, and capped at the chokepoint; already-normalized input passes through byte-identical.
#[test]
fn compact_error_data_scrubs_and_caps_raw_producer_input() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::helpers::session_compact::{CompactErrorKind, compact_error_data};
    let (service, replacement) = crate::sampling::error::SERVICE_NAME_REWRITES[0];
    let raw = format!("{service} exploded:\nsecond line {}", "z".repeat(400));
    let data = compact_error_data(CompactErrorKind::Failed, &raw);
    let message = data["message"].as_str().expect("message key");
    assert!(
        !message.contains(service),
        "service names must be scrubbed at the wire: {message}"
    );
    assert!(
        message.starts_with(&format!("{replacement} exploded: second line")),
        "scrubbed and single-lined: {message}"
    );
    assert!(message.len() <= 300, "capped: {} bytes", message.len());
    assert!(message.ends_with('…'), "truncation marker: {message}");
    let cased = service.to_ascii_uppercase();
    assert_eq!(
        compact_error_data(CompactErrorKind::Failed, &format!("{cased} timed out"))["message"],
        format!("{replacement} timed out")
    );
    let normalized = "API error (status 400 Bad Request): invalid_image: too big";
    assert_eq!(
        compact_error_data(CompactErrorKind::Failed, normalized)["message"],
        normalized
    );
}
/// Prefix strip (nested wrappers included), single-line, and cap.
#[test]
fn user_facing_compact_error_strips_prefix_single_lines_and_caps() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use crate::session::helpers::session_compact::{COMPACT_CANCELLED_MSG, COMPACT_FAILED_PREFIX};
    assert_eq!(
        SessionActor::user_facing_compact_error("compact failed: API error\n  detail  line\t2"),
        "API error detail line 2"
    );
    let nested = fuigo_compaction::sampler::CompactionSampleError::Build(format!(
        "{COMPACT_FAILED_PREFIX}API error (status 400 Bad Request): invalid_image: too big"
    ))
    .to_string();
    assert_eq!(
        SessionActor::user_facing_compact_error(&nested),
        "API error (status 400 Bad Request): invalid_image: too big"
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(
            "COMPACT FAILED: Compaction Sampler Start Failed: connection refused"
        ),
        "connection refused",
        "prefixes strip case-insensitively and in any order"
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(&format!(
            "{}conversation is empty",
            super::COMPACTION_FAILED_GUARD_PREFIX
        )),
        "conversation is empty"
    );
    assert_eq!(
        SessionActor::user_facing_compact_error(COMPACT_CANCELLED_MSG),
        COMPACT_CANCELLED_MSG
    );
    for (pattern, replacement) in crate::sampling::error::SERVICE_NAME_REWRITES {
        assert_eq!(
            SessionActor::user_facing_compact_error(&format!(
                "compact failed: {pattern}: connection reset"
            )),
            format!("{replacement}: connection reset")
        );
    }
    assert_eq!(
        SessionActor::user_facing_compact_error("  no prefix here  "),
        "no prefix here"
    );
    let capped = SessionActor::user_facing_compact_error(&"y".repeat(600));
    assert!(capped.len() <= 300, "capped to {} bytes", capped.len());
    assert!(capped.ends_with('…'), "truncation marker: {capped}");
}
/// `classify_suppress_reason` maps each deterministic-failure shape to its fixed [`SuppressReason`].
#[test]
fn classify_suppress_reason_maps_error_text() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let classify = SessionActor::classify_suppress_reason;
    assert_eq!(
        classify("caller does not have permission … spending-limit reached"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("you have run out of credits"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("API error (status 402 Payment Required): Fuigo usage balance exhausted"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("Fuigo usage limit reached"),
        SuppressReason::CreditBlock
    );
    assert_eq!(
        classify("This model's maximum prompt length is 500000"),
        SuppressReason::Size
    );
    assert_eq!(
        classify("compact failed: The prompt is too long for this model's context window."),
        SuppressReason::Size
    );
    assert_eq!(
        classify("provider error: context_length_exceeded"),
        SuppressReason::Size
    );
    assert_eq!(
        classify("API error (status 401 Unauthorized)"),
        SuppressReason::Auth
    );
    assert_eq!(
        classify("provider returned invalid_request_error: messages.3"),
        SuppressReason::Schema
    );
    assert_eq!(
        classify("upstream 500 internal error"),
        SuppressReason::Other
    );
}
/// `SuppressReason::as_str` is the stable telemetry wire value: BQ/OTLP and dashboards key off these exact strings.
/// Lock them so a rename can't break monitoring.
#[test]
fn suppress_reason_as_str_is_stable() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    assert_eq!(SuppressReason::CreditBlock.as_str(), "credit_block");
    assert_eq!(SuppressReason::Size.as_str(), "size");
    assert_eq!(SuppressReason::Auth.as_str(), "auth");
    assert_eq!(SuppressReason::Schema.as_str(), "schema");
    assert_eq!(SuppressReason::Other.as_str(), "other");
}
mod preserve_prefix {
    use super::super::preserve_inherited_prefix;
    use super::super::project_preserved_reseed_tokens;
    use fuigo_sampling_types::conversation::ConversationItem;
    #[test]
    fn splices_inherited_with_compacted_suffix() {
        let conversation = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("parent q1"),
            ConversationItem::assistant("parent a1"),
            ConversationItem::user("child q1"),
        ];
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("summary"),
        ];
        let items = preserve_inherited_prefix(&conversation, compacted, 3, None).expect("Ok");
        assert_eq!(items.len(), 4);
        assert!(matches!(items[0], ConversationItem::System(_)));
    }
    /// Invariant: a head-only prefix lets compaction shrink the conversation; a whole-transcript prefix does not.
    /// That pinned floor is what causes the compaction loop.
    #[test]
    fn head_only_shrinks_full_transcript_does_not() {
        let mut conversation = vec![ConversationItem::system("sys")];
        for i in 0..8 {
            conversation.push(ConversationItem::user(format!("u{i}")));
            conversation.push(ConversationItem::assistant(format!("a{i}")));
        }
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::assistant("summary"),
        ];
        let fixed =
            preserve_inherited_prefix(&conversation, compacted.clone(), 1, None).expect("Ok");
        assert!(fixed.len() < conversation.len(), "head-only shrinks");
        let buggy = preserve_inherited_prefix(&conversation, compacted, conversation.len(), None)
            .expect("Ok");
        assert!(
            buggy.len() >= conversation.len(),
            "full prefix never shrinks"
        );
    }
    /// The reseed projection calibrates the bytes/4 estimate to real tokens (ratio != 1) and caps at the pre-compaction total.
    /// The release decision then reflects what the trigger applies next turn.
    #[test]
    fn project_preserved_reseed_tokens_calibrates_and_caps() {
        assert_eq!(
            project_preserved_reseed_tokens(30_000, 100_000, 50_000),
            60_000
        );
        assert_eq!(
            project_preserved_reseed_tokens(40_000, 70_000, 35_000),
            70_000
        );
        assert_eq!(
            project_preserved_reseed_tokens(20_000, 40_000, 40_000),
            20_000
        );
        assert_eq!(project_preserved_reseed_tokens(10, 5, 0), 5);
    }
    /// Both prefix and re-injected suffix may carry AGENTS.md; the splice must leave exactly one (else the model sees project instructions twice).
    #[test]
    fn does_not_duplicate_agents_md() {
        let conversation = vec![
            ConversationItem::system("sys"),
            ConversationItem::project_instructions("AGENTS.md"),
            ConversationItem::user("work"),
        ];
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::project_instructions("AGENTS.md"),
            ConversationItem::user("summary"),
        ];
        let items = preserve_inherited_prefix(&conversation, compacted, 2, None).expect("Ok");
        let pi = items
            .iter()
            .filter(|i| super::super::is_project_instructions(i))
            .count();
        assert_eq!(pi, 1, "exactly one project-instructions item, not two");
    }
    #[test]
    fn keeps_reinjected_agents_md_when_prefix_lacks_it() {
        let conversation = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("work"),
        ];
        let compacted = vec![
            ConversationItem::system("sys"),
            ConversationItem::project_instructions("AGENTS.md"),
            ConversationItem::user("summary"),
        ];
        let items = preserve_inherited_prefix(&conversation, compacted, 1, None).expect("Ok");
        let pi = items
            .iter()
            .filter(|i| super::super::is_project_instructions(i))
            .count();
        assert_eq!(
            pi, 1,
            "re-injected AGENTS.md preserved when prefix lacks one"
        );
    }
}
fn api_error_with_context_window(context_window: u64) -> fuigo_sampler::SamplingErrorInfo {
    fuigo_sampler::SamplingErrorInfo {
        kind: fuigo_sampler::SamplingErrorKind::Api,
        status_code: Some(400),
        message: "prompt is too long".to_string(),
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
/// Pre-sampling check uses estimated tokens (includes tool-result delta).
#[tokio::test(flavor = "current_thread")]
async fn test_pre_sampling_uses_estimated_tokens() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(80_000, 100_000, 85, gateway_tx, persistence_tx).await;
            let result = actor.check_auto_compact_needed().await;
            assert!(result.is_none(), "80% should not trigger at 85% threshold");
            actor.chat_state_handle.record_token_usage(90_000);
            let result = actor.check_auto_compact_needed().await;
            assert!(result.is_some(), "90% should trigger");
            let result = result.map(|attempt| attempt.trigger);
            assert_eq!(result.unwrap().percentage, 90);
        })
        .await;
}
/// Model-switch compaction fires when switching to a smaller context window.
#[tokio::test(flavor = "current_thread")]
async fn test_model_switch_compaction_triggers_on_downgrade() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _) = mpsc::unbounded_channel::<PersistenceMsg>();
            let actor = create_test_actor(86_000, 100_000, 85, gateway_tx, persistence_tx).await;
            actor.compaction.previous_model.set(Some(
                crate::session::compaction_config::PreviousModelInfo {
                    model_slug: "large-model".to_string(),
                    context_window: 200_000,
                },
            ));
            let prev = actor.compaction.previous_model.take();
            assert!(prev.is_some());
            let prev = prev.unwrap();
            assert_eq!(prev.context_window, 200_000);
            let cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            assert!(prev.context_window > cfg.context_window.get());
            let total = actor.chat_state_handle.get_estimated_total_tokens().await;
            let trigger = SessionActor::should_auto_compact(
                total,
                cfg.context_window,
                actor.compaction.threshold(),
            );
            assert!(trigger.is_some(), "86% > 85% threshold, should trigger");
            actor.compaction.previous_model.set(Some(
                crate::session::compaction_config::PreviousModelInfo {
                    model_slug: "small-model".to_string(),
                    context_window: 50_000,
                },
            ));
            let prev = actor.compaction.previous_model.take().unwrap();
            assert!(prev.context_window <= cfg.context_window.get());
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn get_transcript_path_returns_some_when_file_exists() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) =
                mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel::<PersistenceMsg>();
            let mut actor =
                create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await;
            actor.compaction.compaction_mode = fuigo_chat_state::CompactionMode::Transcript;
            let session_dir = crate::session::persistence::session_dir(&actor.session_info);
            std::fs::create_dir_all(&session_dir).unwrap();
            let updates_path = session_dir.join("updates.jsonl");
            std::fs::write(&updates_path, "{}\n").unwrap();
            let result = actor.get_transcript_path();
            assert!(result.is_some(), "file exists → Some");
            assert!(
                result.as_ref().unwrap().ends_with("updates.jsonl"),
                "path should end with updates.jsonl, got: {:?}",
                result,
            );
            let hint = actor.transcript_hint().expect("transcript hint present");
            assert!(hint.contains("read the full transcript"));
            assert!(hint.ends_with("updates.jsonl"));
            actor.compaction.compaction_mode = fuigo_chat_state::CompactionMode::Summary;
            assert!(actor.transcript_hint().is_none());
            let _ = std::fs::remove_file(&updates_path);
            let _ = std::fs::remove_dir_all(&session_dir);
        })
        .await;
}

/// P123 (K14, P104): a session whose load-time repair still owes its `.pre-repair` backup. A directory sits where the
/// backup belongs, so no copy can be published; the gate refuses every rewrite of the history file until it is cleared.
/// Returns the chat file and the blocking directory.
fn owe_backup(actor: &SessionActor) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = crate::session::persistence::session_dir(&actor.session_info);
    std::fs::create_dir_all(&dir).unwrap();
    let chat = dir.join(crate::session::storage::CHAT_HISTORY_FILE);
    std::fs::write(&chat, b"{}\n").unwrap();
    let blocker = dir.join("chat_history.jsonl.pre-repair");
    std::fs::create_dir(&blocker).unwrap();
    crate::session::storage::jsonl::load_repair::owe_backup_for_test(&chat);
    (chat, blocker)
}

/// What the session sent to its clients, read from the persistence fixture: `(started, failed, repair notes)`.
async fn compaction_notes(
    actor: &SessionActor,
    persistence_rx: &mut mpsc::UnboundedReceiver<PersistenceMsg>,
) -> (usize, Vec<String>, Vec<String>) {
    use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
    use crate::session::storage::SessionUpdate;
    await_fixture_observations(actor).await;
    let (mut started, mut failed, mut repair) = (0, Vec::new(), Vec::new());
    while let Ok(msg) = persistence_rx.try_recv() {
        if let PersistenceMsg::Update(SessionUpdate::Fuigo(notif)) = msg {
            match notif.update {
                FuigoSessionUpdate::AutoCompactStarted { .. } => started += 1,
                FuigoSessionUpdate::AutoCompactFailed { error } => failed.push(error),
                FuigoSessionUpdate::HistoryRepaired { message } => repair.push(message),
                _ => {}
            }
        }
    }
    (started, failed, repair)
}

/// P123 (P104, Astra P96 r3 MEDIUM): a manual compaction refused because the backup is owed must not first send the
/// memory-save request to the model. The pre-compaction flush step counts the compaction before it decides to flush,
/// so a refused compaction leaves the counter at zero.
#[tokio::test(flavor = "current_thread")]
async fn a_refused_manual_compaction_does_not_start_a_memory_flush() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    use std::sync::atomic::Ordering::Relaxed;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await);
            owe_backup(&actor);
            let error = actor
                .run_compact(None)
                .await
                .expect_err("the compaction is refused");
            let message = crate::sampling::error::acp_error_message(&error);
            assert!(
                message.contains("could not be backed up"),
                "says why: {message}"
            );
            assert_eq!(
                actor.compaction.count.load(Relaxed),
                0,
                "no pre-compaction memory flush step may run for a compaction that is refused"
            );
        })
        .await;
}

/// P123 (P104, Astra P96 r3 LOW): an automatic compaction refused because the backup is owed shows its failure note
/// once, then stays quiet (no "started" and no "failed" note) until the backup can be made. The refusal itself is still
/// returned each time, so the turn loop knows nothing was compacted.
#[tokio::test(flavor = "current_thread")]
async fn an_auto_compaction_refused_for_the_backup_shows_its_note_once() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, mut persistence_rx) = mpsc::unbounded_channel();
            let mut actor =
                create_test_actor(180_000, 200_000, 85, gateway_tx, persistence_tx).await;
            give_test_writer(&mut actor);
            let actor = Arc::new(actor);
            let (_chat, blocker) = owe_backup(&actor);
            let trigger = || AutoCompactTriggerInfo {
                tokens_used: 180_000,
                context_window: 200_000,
                percentage: 90,
                idle: false,
            };
            for _ in 0..3 {
                let error = actor
                    .run_compact_only(trigger(), false)
                    .await
                    .expect_err("an automatic compaction is refused while the backup is owed");
                let message = crate::sampling::error::acp_error_message(&error);
                assert!(
                    message.contains("could not be backed up"),
                    "says why: {message}"
                );
            }
            let (started, failed, _) = compaction_notes(&actor, &mut persistence_rx).await;
            assert_eq!(
                failed.len(),
                1,
                "one failure note for three refused triggers: {failed:?}"
            );
            assert!(
                failed[0].contains("backup"),
                "the note names the cause: {}",
                failed[0]
            );
            assert_eq!(
                started, 0,
                "a refused compaction never announces that it started"
            );
            // Once the backup can be made the gate opens by itself.
            std::fs::remove_dir(&blocker).unwrap();
            assert!(
                crate::session::storage::jsonl::load_repair::history_rewrite_refusal(
                    &actor.session_info,
                    actor.rebuild_spec.session_writer.as_ref(),
                    "compact"
                )
                .is_none(),
                "clearing the blocker lets the backup be made and opens the gate"
            );
        })
        .await;
}

/// P123 (P104, Astra P96 r3 MEDIUM): the background two-pass prefire sends a summarization request; with the backup owed
/// the compaction it prepares would be refused, so the request must not go out.
#[tokio::test(flavor = "current_thread")]
async fn the_prefire_pass_is_not_started_while_the_backup_is_owed() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(214_000, 200_000, 85, gateway_tx, persistence_tx).await;
            assert!(
                actor.should_prefire_two_pass().await,
                "precondition: usage is past the prefire line"
            );
            owe_backup(&actor);
            assert!(
                !actor.should_prefire_two_pass().await,
                "a prefire request must not be sent for a compaction that is refused"
            );
        })
        .await;
}
// ---- P189 round 3 group C: the model gate holds through compaction ----
/// Unparks the session tree when a test ends (also on a failed assertion), so a parked id never leaks into another test.
struct UnparkOnDrop(String);
impl Drop for UnparkOnDrop {
    fn drop(&mut self) {
        crate::session::quiesce::unpark(&self.0);
    }
}
fn park_session(session_id: &str) -> UnparkOnDrop {
    use crate::session::quiesce::{ParkMode, begin_park, complete_park};
    let op = begin_park(session_id, ParkMode::Hold).expect("park");
    assert!(complete_park(session_id, op));
    UnparkOnDrop(session_id.to_owned())
}
fn minted_history() -> Vec<ConversationItem> {
    vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
        ConversationItem::assistant("hi"),
        ConversationItem::user("more"),
        ConversationItem::assistant("done"),
    ]
}
/// The actor pointed at a fresh mock model endpoint, with a client prepared BEFORE any park (the gap the gate must cover).
async fn actor_with_prepared_client() -> (
    Arc<SessionActor>,
    fuigo_test_support::MockInferenceServer,
    fuigo_sampler::SamplingClient,
) {
    let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
    let actor = Arc::new(create_test_actor(10_000, 200_000, 85, gateway_tx, persistence_tx).await);
    actor
        .chat_state_handle
        .replace_conversation(minted_history());
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .expect("mock inference server");
    actor
        .handle_set_session_model(
            switch_target_config("gate-model", server.url()),
            false,
            false,
            false,
            true,
            85.into(),
            Default::default(),
            None,
            None,
        )
        .await
        .expect("switch");
    let client = actor
        .prepare_chat_completion(false, crate::session::acp_session::CallRole::Main)
        .await
        .expect("client");
    (actor, server, client)
}
/// A compaction request prepared before the park but sent after it must wait for the unpark.
#[tokio::test(flavor = "current_thread")]
async fn compaction_request_prepared_before_a_park_is_not_sent_while_parked() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, server, client) = actor_with_prepared_client().await;
            let session_id = actor.session_info.id.0.to_string();
            let sampling_config = actor
                .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                .await;
            let parked = park_session(&session_id);
            let cancel = tokio_util::sync::CancellationToken::new();
            let run = tokio::task::spawn_local({
                let session = actor.session_info.id.clone();
                async move {
                    crate::session::helpers::session_compact::generate_session_compact(
                        minted_history(),
                        0,
                        Vec::new(),
                        Vec::new(),
                        client,
                        session,
                        &sampling_config,
                        std::time::Duration::from_secs(30),
                        0,
                        crate::util::config::CompactionToolChoice::Auto,
                        &cancel,
                    )
                    .await
                    .map(|_| ())
                }
            });
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            assert_eq!(
                server.requests().len(),
                0,
                "a compaction request was sent while parked"
            );
            drop(parked);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(20), run).await;
            assert!(
                !server.requests().is_empty(),
                "the compaction request must go out after the unpark"
            );
        })
        .await;
}
/// A subagent's compaction retry (the sampler's next attempt) waits while its PARENT is parked.
#[tokio::test(flavor = "current_thread")]
async fn subagent_compaction_retry_is_not_sent_while_the_parent_is_parked() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            use fuigo_compaction::{CompactionPrompt, CompactionSampler};
            let (actor, server, client) = actor_with_prepared_client().await;
            let child = actor.session_info.id.0.to_string();
            let parent = format!("{child}-parent");
            let _link = crate::session::quiesce::SessionGuard::new(&child, Some(&parent));
            let sampling_config = actor
                .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                .await;
            let sampler =
                crate::session::helpers::full_replace_compaction::ShellCompactionSampler::new(
                    false,
                    None,
                    Vec::new(),
                    Vec::new(),
                    0,
                    client,
                    actor.summary_usage_recorder(
                        &actor.compaction_sampling_snapshot().await.unwrap(),
                    ),
                    actor.session_info.id.clone(),
                    sampling_config,
                    std::time::Duration::from_secs(30),
                    0,
                    crate::util::config::CompactionToolChoice::Auto,
                    tokio_util::sync::CancellationToken::new(),
                );
            let parked = park_session(&parent);
            let run = tokio::task::spawn_local(async move {
                let prompt = CompactionPrompt {
                    system: String::new(),
                    user: String::new(),
                };
                let _ = sampler
                    .sample_compaction(
                        &minted_history()[1..],
                        &prompt,
                        std::time::Duration::from_secs(30),
                    )
                    .await;
            });
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            assert_eq!(
                server.requests().len(),
                0,
                "a subagent compaction attempt was sent under a parked parent"
            );
            drop(parked);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(20), run).await;
            assert!(
                !server.requests().is_empty(),
                "the attempt must go out after the unpark"
            );
        })
        .await;
}
/// A prefire pass-1 dispatched before the park but running after it makes no model call.
#[tokio::test(flavor = "current_thread")]
async fn prefire_pass1_dispatched_before_a_park_makes_no_model_call_while_parked() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, server, _client) = actor_with_prepared_client().await;
            let session_id = actor.session_info.id.0.to_string();
            let parked = park_session(&session_id);
            let run = tokio::task::spawn_local({
                let actor = actor.clone();
                async move {
                    let settings = actor.compaction_sampling_snapshot().await.unwrap();
                    actor
                        .run_prefire_pass1(&settings, actor.compaction.tool_choice, false)
                        .await;
                }
            });
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            assert_eq!(
                server.requests().len(),
                0,
                "prefire pass-1 called the model while parked"
            );
            drop(parked);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(20), run).await;
        })
        .await;
}
/// A server's own context-length error compacts even when the response carries no context-window header.
fn context_length_error_without_metadata() -> fuigo_sampler::SamplingErrorInfo {
    fuigo_sampler::SamplingErrorInfo {
        kind: fuigo_sampler::SamplingErrorKind::Api,
        status_code: Some(400),
        message: "This model's maximum context length is 200000 tokens".into(),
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
    }
}
/// Runs `handle_sampling_failure` against a compaction backend that always answers 400, so an attempted compaction is observable as sticky suppression.
/// Returns whether compaction was attempted and the counter afterwards.
async fn overflow_recovery_attempts_compaction(
    consecutive_before: u32,
    error: fuigo_sampler::SamplingErrorInfo,
) -> (bool, u32) {
    use crate::session::compaction_config::SUPPRESS_NONE;
    let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
    let actor = Arc::new(create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await);
    let base_url = spawn_deterministic_400_server().await;
    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    cfg.base_url = base_url;
    actor.chat_state_handle.update_sampling_config(cfg);
    actor.chat_state_handle.replace_conversation(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
    ]);
    actor
        .compaction
        .overflow_compactions_since_response
        .set(consecutive_before);
    let result = actor
        .handle_sampling_failure(
            error,
            0,
            transient_state(0, true),
            false,
            TurnParkState::Fresh,
        )
        .await;
    assert!(
        result.is_err(),
        "the mock backend rejects every request, so recovery cannot succeed"
    );
    (
        actor.compaction.auto_compact_suppressed.load(Relaxed) != SUPPRESS_NONE,
        actor.compaction.overflow_compactions_since_response.get(),
    )
}
/// After a 413 for the question the first summary is already smaller; after another overflow it has the whole history.
#[tokio::test(flavor = "current_thread")]
async fn the_first_summary_after_a_413_is_smaller_than_the_refused_question() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            for (status, whole) in [(413, false), (400, true)] {
                let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
                let actor = Arc::new(
                    create_test_actor(50_000, 200_000, 85, gateway_tx, persistence_tx).await,
                );
                let (base_url, requests) = spawn_capturing_status_body_server(
                    413,
                    r#"{"error":{"type":"request_error","message":"Request failed."}}"#,
                )
                .await;
                let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
                cfg.base_url = base_url;
                actor.chat_state_handle.update_sampling_config(cfg);
                let mut history = vec![ConversationItem::system("sys")];
                history.extend(messages(40));
                actor.chat_state_handle.replace_conversation(history);
                let mut error = context_length_error_without_metadata();
                error.status_code = Some(status);
                actor
                    .handle_sampling_failure(
                        error,
                        0,
                        transient_state(0, true),
                        false,
                        TurnParkState::Fresh,
                    )
                    .await
                    .err()
                    .expect("the mock refuses every summary");
                let first = kept(&requests.lock().unwrap()[0]);
                assert_eq!(first == 40, whole, "status {status}: {first} of 40");
            }
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn context_length_error_without_window_header_attempts_compaction() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (attempted, counted) =
                overflow_recovery_attempts_compaction(0, context_length_error_without_metadata())
                    .await;
            assert!(
                attempted,
                "an overflow reported only in the message must compact"
            );
            assert_eq!(counted, 1, "the attempt is counted");
        })
        .await;
}
#[tokio::test(flavor = "current_thread")]
async fn overflow_compaction_stops_after_three_consecutive_refills() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (attempted, _) =
                overflow_recovery_attempts_compaction(2, context_length_error_without_metadata())
                    .await;
            assert!(attempted, "the third consecutive refill still runs");
            let (attempted, counted) =
                overflow_recovery_attempts_compaction(3, context_length_error_without_metadata())
                    .await;
            assert!(
                !attempted,
                "the fourth consecutive overflow must not compact again"
            );
            assert_eq!(counted, 3, "the cap leaves the counter alone");
        })
        .await;
}
/// A rate limit that happens to use size wording is not an overflow and never compacts.
#[tokio::test(flavor = "current_thread")]
async fn rate_limited_size_wording_does_not_compact() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let mut error = context_length_error_without_metadata();
            error.kind = fuigo_sampler::SamplingErrorKind::RateLimited;
            error.status_code = Some(429);
            let (attempted, counted) = overflow_recovery_attempts_compaction(0, error).await;
            assert!(!attempted);
            assert_eq!(counted, 0);
        })
        .await;
}
/// A long tool turn whose PostToolUse hooks appended large notes: the notes are ordinary conversation items, so the very next
/// request is gated by both the threshold check and the pre-flight overflow check. The turn compacts instead of overflowing.
#[tokio::test(flavor = "current_thread")]
async fn large_post_tool_use_hook_note_triggers_compaction_before_the_next_request() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor = create_test_actor(1_000, 10_000, 85, gateway_tx, persistence_tx).await;
            assert!(
                actor.check_preflight_overflow().await.is_none(),
                "a small context is not an overflow"
            );
            let note = format!(
                "Additional context from PostToolUse hook 'audit':\n{}",
                "line of hook output\n".repeat(20_000)
            );
            actor
                .chat_state_handle
                .push_user_message(ConversationItem::system_reminder(&note));
            assert!(
                actor.check_preflight_overflow().await.is_some(),
                "hook output that pushes the estimate past the window must trigger pre-flight compaction"
            );
            assert!(
                actor.check_auto_compact_needed().await.is_some(),
                "and the pre-sampling threshold check must see it too"
            );
        })
        .await;
}

const FLUX: &str = "http://api.fluxrouter.ai/v1";

/// A catalog of one known row per `(wire name, window)`. `user` is the threshold of the user's `[session]` table.
fn manager_with(
    rows: &[(&str, u64)],
    user: Option<u8>,
    edit: impl Fn(&mut crate::agent::config::ModelInfo),
) -> crate::agent::models::ModelsManager {
    let mut cfg = crate::agent::config::Config::default();
    cfg.session.auto_compact_threshold_percent = user;
    let models = rows
        .iter()
        .map(|(name, window)| {
            let mut entry = crate::agent::config::ModelEntry::fallback(name, &cfg.endpoints);
            entry.info.base_url = FLUX.to_owned();
            entry.info.context_window = std::num::NonZeroU64::new(*window).unwrap();
            edit(&mut entry.info);
            (name.to_string(), entry)
        })
        .collect();
    let auth = Arc::new(crate::auth::AuthManager::new(
        &crate::util::fuigo_home::fuigo_home(),
        crate::auth::FuigoComConfig::default(),
    ));
    crate::agent::models::ModelsManager::new(None, models, acp::ModelId::new("default"), auth, cfg)
}

/// One compaction against a provider that refuses every summary request.
struct Compaction {
    base_url: Option<&'static str>,
    model: &'static str,
    window: u64,
    /// Messages of 1,001 estimated tokens each, marked `<000>`, `<001>`, ...
    messages: usize,
    images: usize,
    /// Estimated tokens of the system prompt, which no rung can shorten.
    system: usize,
    /// The last answered request: its model, its estimate and the provider's count of it.
    density: Option<(&'static str, u64, u64)>,
}
const ON_FLUX: Compaction = Compaction {
    base_url: Some(FLUX),
    model: "kimi-k2-6",
    window: 100_000,
    messages: 95,
    images: 0,
    system: 1,
    density: None,
};

static MOCK: tokio::sync::OnceCell<(String, Arc<std::sync::Mutex<Vec<String>>>)> =
    tokio::sync::OnceCell::const_new();

#[tokio::test(flavor = "current_thread")]
async fn flux_forwarder_limits_summary_size_and_starts_early_only_when_declared() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let home = fuigo_test_support::FuigoHome::new();
    let _env = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    for enabled in [false, true] {
        let local = Compaction {
            base_url: None,
            ..ON_FLUX
        };
        let (bodies, told) = local.run().await;
        assert!(!bodies.is_empty());
        assert_eq!(told, enabled);
        if enabled {
            assert!(bodies.iter().all(|body| (50..80).contains(&kept(body))));
        } else {
            assert_eq!(kept(&bodies[0]), 95);
        }
        let base = &MOCK.get().unwrap().0;
        let manager = manager_with(&[(ON_FLUX.model, ON_FLUX.window)], None, |info| {
            info.base_url.clone_from(base);
        });
        let trigger = tokio::task::LocalSet::new()
            .run_until(threshold(base, ON_FLUX.model, manager))
            .await;
        assert_eq!(trigger, if enabled { (75, true) } else { (85, false) });
        if !enabled {
            std::fs::write(
                home.path().join("config.toml"),
                format!("flux_forwarder = '{base}'"),
            )
            .unwrap();
            crate::agent::config::install_system_proxy();
        }
    }
}

impl Compaction {
    /// The bodies the provider got, and whether the user was told that the oldest part is left out.
    async fn run(self) -> (Vec<String>, bool) {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
                let used = self.window * 95 / 100;
                let mut actor =
                    create_test_actor(used, self.window, 75, gateway_tx, persistence_tx).await;
                // One mock per process: the sampler shares one HTTP client, which reads its proxy when it is built.
                let (server, requests) = MOCK
                    .get_or_init(|| {
                        spawn_capturing_status_body_server(
                            413,
                            r#"{"error":{"type":"request_error","message":"Request failed."}}"#,
                        )
                    })
                    .await
                    .clone();
                requests.lock().unwrap().clear();
                // Flux is an exact host, so its requests reach the mock through a proxy. Nothing leaves the machine.
                let _proxies: Vec<_> = ["HTTP_PROXY", "http_proxy"]
                    .map(|key| fuigo_test_support::EnvGuard::set(key, &server))
                    .into();
                let _no_proxy: Vec<_> = ["NO_PROXY", "no_proxy"]
                    .map(fuigo_test_support::EnvGuard::unset)
                    .into();
                let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
                cfg.base_url = self.base_url.map_or(server, str::to_owned);
                // Keep the catalog pair known so a mismatched endpoint cannot mask the route decision.
                actor.models_manager = manager_with(&[(self.model, self.window)], None, |info| {
                    info.base_url.clone_from(&cfg.base_url);
                });
                let actor = Arc::new(actor);
                cfg.model = self.model.to_owned();
                actor.chat_state_handle.update_sampling_config(cfg);
                let mut history = vec![ConversationItem::system("sys ".repeat(self.system))];
                history.extend(messages(self.messages));
                if self.images > 0 {
                    history.push(ConversationItem::assistant_tool_calls(vec![
                        fuigo_sampling_types::ToolCall {
                            id: Arc::<str>::from("shots"),
                            name: "run_terminal_command".to_string(),
                            arguments: Arc::<str>::from("{}"),
                        },
                    ]));
                    let image = fuigo_sampling_types::ContentPart::Image {
                        url: Arc::<str>::from("data:image/png;base64,AAAA"),
                    };
                    history.push(ConversationItem::ToolResult(
                        fuigo_sampling_types::ToolResultItem {
                            rejected_image_parts: Vec::new(),
                            screen: None,
                            tool_call_id: "shots".to_string(),
                            content: Arc::<str>::from("screenshots"),
                            images: vec![image; self.images],
                        },
                    ));
                }
                actor.chat_state_handle.replace_conversation(history);
                actor.chat_state_handle.record_token_usage(used);
                actor.compaction.density.replace(
                    self.density
                        .map(|(model, sent, counted)| (model.to_owned(), sent, counted)),
                );
                actor
                    .run_compact_only(
                        AutoCompactTriggerInfo {
                            tokens_used: used,
                            context_window: self.window,
                            percentage: 95,
                            idle: false,
                        },
                        false,
                    )
                    .await
                    .expect_err("the mock refuses every summary request");
                let bodies = requests.lock().unwrap().clone();
                (bodies, actor.compaction.cut_notice.get())
            })
            .await
    }
}
fn messages(count: usize) -> Vec<ConversationItem> {
    (0..count)
        .map(|i| {
            let text = format!("<{i:03}>{}", "word ".repeat(800));
            if i % 2 == 0 {
                ConversationItem::user(&text)
            } else {
                ConversationItem::assistant(&text)
            }
        })
        .collect()
}
/// How many of the marked messages a body still has. The limit covers the messages, the prompt, the tools and the
/// images, not the JSON around them, so the tests count messages.
fn kept(body: &str) -> u64 {
    (0..200)
        .filter(|i| body.contains(&format!("<{i:03}>")))
        .count() as u64
}

/// A turn that jumped to 95%: on Flux no rung of the summary ladder is over 80% of the window, and the user is told.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_no_summary_request_is_over_80_percent_of_the_window() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let (bodies, told) = ON_FLUX.run().await;
    assert_eq!(bodies.len(), 2, "fitted, then lossy");
    for body in &bodies {
        assert!((50..80).contains(&kept(body)), "{}", kept(body));
        assert!(body.contains("<094>"), "the newest message is kept");
    }
    assert!(told);
}

/// Dense text and a trimmed turn: the last request was 30K by our estimate and 60K by the provider's count,
/// the untrimmed history is 90K by our estimate. The limit is 80K of the provider's tokens, so 40K of ours.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_the_limit_follows_the_provider_count_of_the_request_that_was_sent() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let (bodies, _) = Compaction {
        messages: 90,
        density: Some(("kimi-k2-6", 30_000, 60_000)),
        ..ON_FLUX
    }
    .run()
    .await;
    let counts: Vec<_> = bodies.iter().map(|body| kept(body)).collect();
    assert!((25..=40).contains(&counts[0]), "{counts:?}");
    // Both steps have the same limit, so the refused request is cut further instead of sent again.
    assert!(
        counts[1..].iter().all(|n| (10..25).contains(n)),
        "{counts:?}"
    );
    // Another model's count says nothing about this one, and a count below the estimate never loosens the limit.
    for density in [("old-model", 30_000, 60_000), ("kimi-k2-6", 60_000, 30_000)] {
        let (bodies, _) = Compaction {
            messages: 90,
            density: Some(density),
            ..ON_FLUX
        }
        .run()
        .await;
        assert!((50..80).contains(&kept(&bodies[0])), "{density:?}");
    }
}

/// Everything fits under 80%: the first request has the whole history, and nothing is said.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_a_history_that_fits_is_sent_whole() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let (bodies, told) = Compaction {
        messages: 60,
        ..ON_FLUX
    }
    .run()
    .await;
    assert_eq!(bodies.len(), 3, "verbatim, fitted, lossy");
    assert_eq!(kept(&bodies[0]), 60);
    assert!(!told);
}

/// Elsewhere, and for `flux-auto` and a Flux tier at its floor, a history over 80% is sent whole first, as before.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_other_endpoints_and_flux_auto_are_not_limited() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    for (base_url, model) in [
        (None, "kimi-k2-6"),
        (Some(FLUX), "flux-auto"),
        (Some(FLUX), "flux-standard"),
    ] {
        let (bodies, told) = Compaction {
            base_url,
            model,
            messages: 85,
            density: Some((model, 30_000, 60_000)),
            ..ON_FLUX
        }
        .run()
        .await;
        assert_eq!(bodies.len(), 3, "verbatim, fitted, lossy");
        assert_eq!(kept(&bodies[0]), 85);
        assert!(!told);
    }
}

/// R-268 (3), every provider: the history does not fit the window, so the first request is already the fitted one.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_a_history_over_the_window_starts_at_the_fitted_rung() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let (bodies, told) = Compaction {
        base_url: None,
        messages: 130,
        ..ON_FLUX
    }
    .run()
    .await;
    assert_eq!(bodies.len(), 2, "fitted, then lossy");
    assert!((50..100).contains(&kept(&bodies[0])) && bodies[0].contains("<129>"));
    assert!(!told, "the notice is about Flux");
}

/// The verbatim rung keeps the images inside tool results, and the limit counts them: 70 messages and 20 images.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_the_limit_counts_the_images_inside_tool_results() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let (bodies, _) = Compaction {
        messages: 70,
        images: 20,
        ..ON_FLUX
    }
    .run()
    .await;
    assert_eq!(bodies[0].matches("base64,AAAA").count(), 20);
    let size = kept(&bodies[0]) * 1_001 + fuigo_token_estimation::estimate_image_tokens(20);
    assert!((50_000..=80_000).contains(&size), "{size}");
}

/// The reserve of 32,768 tokens is larger than a 16K window. Most of the history has to survive the fit.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_a_16k_window_keeps_a_useful_part_of_its_history() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    for base_url in [Some(FLUX), None] {
        let (bodies, _) = Compaction {
            base_url,
            window: 16_384,
            messages: 18,
            ..ON_FLUX
        }
        .run()
        .await;
        assert!((8..=13).contains(&kept(&bodies[0])), "{}", kept(&bodies[0]));
        assert!(bodies[0].contains("<017>"));
    }
}

/// The system prompt alone is over the limit, so no rung fits. The smallest request goes out once and the user is told:
/// no session may end up without any summary.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_the_last_rung_is_sent_even_when_nothing_fits() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let (bodies, told) = Compaction {
        messages: 10,
        system: 90_000,
        ..ON_FLUX
    }
    .run()
    .await;
    assert_eq!(bodies.len(), 1, "only the last rung");
    assert!(told);
}

/// Both passes of the two-pass path go through the same check: a tail of 90K is not sent, a small one is.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_a_two_pass_request_over_the_limit_is_not_sent() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let mut actor =
                create_test_actor(95_000, 100_000, 75, gateway_tx, persistence_tx).await;
            actor.models_manager = manager_with(&[("kimi-k2-6", 100_000)], None, |_| {});
            let (server, requests) = spawn_capturing_status_body_server(413, "{}").await;
            let _proxies: Vec<_> = ["HTTP_PROXY", "http_proxy"]
                .map(|key| fuigo_test_support::EnvGuard::set(key, &server))
                .into();
            let _no_proxy: Vec<_> = ["NO_PROXY", "no_proxy"]
                .map(fuigo_test_support::EnvGuard::unset)
                .into();
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = FLUX.to_owned();
            cfg.model = "kimi-k2-6".to_owned();
            actor.chat_state_handle.update_sampling_config(cfg);
            assert!(actor.two_pass_sample(messages(90)).await.is_none());
            assert!(requests.lock().unwrap().is_empty(), "90K is not sent");
            assert!(actor.two_pass_sample(messages(50)).await.is_none());
            assert_eq!(requests.lock().unwrap().len(), 1, "50K is sent");
        })
        .await;
}

/// The threshold in force and whether a session at 80% of its window compacts, after the session's own checks.
async fn threshold(
    base_url: &str,
    wire: &str,
    manager: crate::agent::models::ModelsManager,
) -> (u8, bool) {
    threshold_at(100_000, base_url, wire, manager).await
}
async fn threshold_at(
    window: u64,
    base_url: &str,
    wire: &str,
    manager: crate::agent::models::ModelsManager,
) -> (u8, bool) {
    let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
    let used = window * 80 / 100;
    let mut actor = create_test_actor(used, window, 85, gateway_tx, persistence_tx).await;
    actor.models_manager = manager;
    let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
    cfg.base_url = base_url.to_owned();
    cfg.model = wire.to_owned();
    actor.chat_state_handle.update_sampling_config(cfg);
    let compacts = actor.check_auto_compact_needed().await.is_some();
    (actor.compaction.threshold(), compacts)
}

/// Trigger and limit have one answer, from the name on the wire.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_the_trigger_is_75_where_flux_cuts_unless_the_user_set_a_number() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _env = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    tokio::task::LocalSet::new()
        .run_until(async {
            let rows = [("flux-auto", 100_000), ("kimi-k2-6", 100_000)];
            let known = |user| manager_with(&rows, user, |_| {});
            assert_eq!(threshold(FLUX, "flux-auto", known(None)).await, (85, false));
            assert_eq!(threshold(FLUX, "kimi-k2-6", known(None)).await, (75, true));
            // The user's number stays. (The actor holds 85 here, which is what the resolver gave it.)
            assert_eq!(
                threshold(FLUX, "kimi-k2-6", known(Some(85))).await,
                (85, false)
            );
            // A guessed window is nothing to go by, a name outside the catalog neither.
            let guessed = manager_with(&rows, None, |info| info.window_unknown = true);
            assert_eq!(threshold(FLUX, "kimi-k2-6", guessed).await, (85, false));
            assert_eq!(
                threshold(FLUX, "not-listed", known(None)).await,
                (85, false)
            );
            for other in [
                "https://api.openai.com/v1",
                "https://api.fluxrouter.ai.evil.example/v1",
            ] {
                assert_eq!(
                    threshold(other, "kimi-k2-6", known(None)).await,
                    (85, false)
                );
            }
        })
        .await;
}

/// We hold Flux's own tiers at 129,024 and Flux allows them far more, so nothing is cut there. Above the floor,
/// where only the user's own window can put them, the rule applies.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_a_router_tier_counts_only_above_its_floor() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _env = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    tokio::task::LocalSet::new()
        .run_until(async {
            // Each tier's floor: standard 129,024, reasoning 500,000 (its own variant window).
            for (tier, above) in [("flux-standard", 200_000), ("flux-reasoning", 600_000)] {
                for (window, expected) in [(128_000, (85, false)), (above, (75, true))] {
                    let manager = manager_with(&[(tier, window)], None, |_| {});
                    assert_eq!(
                        threshold_at(window, FLUX, tier, manager).await,
                        expected,
                        "{tier} {window}"
                    );
                }
            }
        })
        .await;
}

/// The turn's own recovery (compact and resend) uses the structured code first.
#[test]
fn fluxfit_the_turn_recovers_from_overflow_bodies_only() {
    for (status, body, overflow) in [
        // Flux, Chat Completions, measured on staging 2026-12-11.
        (
            413,
            r#"{"error":{"message":"context_window_exceeded","type":"None","param":"None","code":"413","provider_specific_fields":{"error":"context_window_exceeded","reason":"Request needs ~524111 tokens (input + output headroom) but exceeds the context window of every model eligible for this tier.","required_tokens":524111}}}"#,
            true,
        ),
        (
            413,
            r#"{"error":{"error":"context_window_exceeded","reason":"r","required_tokens":9}}"#,
            true,
        ),
        (
            400,
            r#"{"error":{"message":"m","type":"t","code":"context_window_exceeded"}}"#,
            true,
        ),
        (
            413,
            r#"{"error":{"error":"context_window_unknown","reason":"r"}}"#,
            false,
        ),
        (
            413,
            r#"{"error":{"message":"m","type":"t","code":"context_window_unknown"}}"#,
            false,
        ),
        (
            429,
            r#"{"error":{"message":"Request too large","type":"tokens","code":"rate_limit_exceeded"}}"#,
            false,
        ),
    ] {
        let status = reqwest::StatusCode::from_u16(status).unwrap();
        let err =
            fuigo_sampler::SamplingErrorInfo::from(&fuigo_sampling_types::SamplingError::Api {
                status,
                message: fuigo_sampling_types::user_facing_api_error_message(
                    status,
                    body.as_bytes(),
                ),
                model_metadata: None,
                retry_after_secs: None,
                should_retry: None,
                error_code: fuigo_sampling_types::parse_error_code(body.as_bytes()),
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            });
        assert_eq!(
            super::error_names_context_overflow(&err),
            overflow,
            "{body}"
        );
    }
}

/// The cap is applied when the threshold is read: back on `flux-auto`, the session has its own number again.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_back_on_flux_auto_the_resolved_threshold_is_in_force_again() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let _env = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let mut actor =
                create_test_actor(80_000, 100_000, 85, gateway_tx, persistence_tx).await;
            let rows = [("flux-auto", 100_000), ("kimi-k2-6", 100_000)];
            actor.models_manager = manager_with(&rows, None, |_| {});
            for (wire, percent) in [("flux-auto", 85), ("kimi-k2-6", 75), ("flux-auto", 85)] {
                let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
                cfg.base_url = FLUX.to_owned();
                cfg.model = wire.to_owned();
                actor.chat_state_handle.update_sampling_config(cfg);
                let compacts = actor.check_auto_compact_needed().await.is_some();
                assert_eq!(
                    (actor.compaction.threshold(), compacts),
                    (percent, percent == 75)
                );
            }
        })
        .await;
}

/// What the provider counted for a model is forgotten when the session leaves it, also when it comes back.
#[tokio::test(flavor = "current_thread")]
async fn fluxfit_a_model_switch_there_and_back_forgets_the_density() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    tokio::task::LocalSet::new()
        .run_until(async {
            let (gateway_tx, _gateway_rx) = mpsc::unbounded_channel();
            let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
            let actor =
                Arc::new(create_test_actor(1_000, 100_000, 85, gateway_tx, persistence_tx).await);
            actor
                .compaction
                .density
                .replace(Some(("model-a".to_owned(), 30_000, 60_000)));
            for model in ["model-b", "model-a"] {
                actor
                    .handle_set_session_model(
                        switch_target_config(model, fuigo_test_support::refused_loopback_url()),
                        false,
                        false,
                        false,
                        true,
                        85.into(),
                        Default::default(),
                        None,
                        None,
                    )
                    .await
                    .expect("switch");
            }
            assert!(actor.compaction.density.borrow().is_none());
        })
        .await;
}

pub(in crate::session::acp_session) async fn with_compaction_test(
    test: impl std::future::Future<Output = ()>,
) {
    if !fuigo_test_support::env::rerun_in_own_process() {
        let _home = fuigo_test_support::FuigoHome::new();
        tokio::task::LocalSet::new().run_until(test).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn r368_lossy_auto_compaction_keeps_the_unconsumed_tool_pair() {
    with_compaction_test(async {
        let (actor, _server, _observed) = compaction_actor(
            2_000_000,
            20,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("read the notes"),
                tool_calls(&["call_consumed"]),
                ConversationItem::tool_result("call_consumed", "old tool output"),
                ConversationItem::assistant("I will read another file"),
                tool_calls(&["call_pending"]),
            ],
        )
        .await;
        assert!(!actor.two_pass_active());
        let chat = &actor.chat_state_handle;
        chat.record_token_usage(399_000);
        assert!(actor.check_auto_compact_needed().await.is_none());
        let output = "unconsumed tool output\n".repeat(500);
        chat.push_tool_result(ConversationItem::tool_result(
            "call_pending",
            output.clone(),
        ));
        let trigger = actor
            .check_auto_compact_needed()
            .await
            .expect("tool result crossed 400K");
        chat.push_user_message(ConversationItem::user("Continue with the tool result"));
        actor.run_auto_compaction(trigger, false).await.unwrap();
        let history = chat.get_conversation().await;
        let ids: Vec<_> = history
            .iter()
            .filter_map(|item| match item {
                ConversationItem::Assistant(assistant) => Some(assistant),
                _ => None,
            })
            .flat_map(|item| item.tool_calls.iter().map(|call| call.id.as_ref()))
            .collect();
        let results: Vec<_> = history
            .iter()
            .filter_map(|item| match item {
                ConversationItem::ToolResult(result) => {
                    Some((result.tool_call_id.as_str(), result.content.as_ref()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["call_pending"]);
        assert_eq!(results, [("call_pending", output.as_str())]);
    })
    .await;
}

async fn compaction_actor(
    window: u64,
    threshold: u8,
    history: Vec<ConversationItem>,
) -> (
    Arc<SessionActor>,
    fuigo_test_support::MockInferenceServer,
    mpsc::UnboundedReceiver<PersistenceMsg>,
) {
    let (gateway, _) = mpsc::unbounded_channel();
    let (persistence, observed) = mpsc::unbounded_channel();
    let mut actor = create_test_actor(0, window, threshold, gateway, persistence).await;
    actor.compaction.verbatim_input = false;
    let server = fuigo_test_support::MockInferenceServer::start()
        .await
        .unwrap();
    server.set_response("Summary of prior work. ".repeat(30));
    let chat = &actor.chat_state_handle;
    let mut config = chat.get_sampling_config().await.unwrap();
    config.base_url = server.url();
    chat.update_sampling_config(config);
    chat.replace_conversation(history);
    (Arc::new(actor), server, observed)
}

fn tool_calls(ids: &[&str]) -> ConversationItem {
    ConversationItem::assistant_tool_calls(
        ids.iter()
            .map(|&id| fuigo_sampling_types::ToolCall {
                id: id.into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            })
            .collect(),
    )
}

#[tokio::test(flavor = "current_thread")]
async fn r381_same_model_window_switch_rejects_stale_compaction() {
    with_compaction_test(async {
        let (mut actor, server, mut observed) = compaction_actor(
            256_000,
            20,
            vec![
                ConversationItem::system("Keep working"),
                ConversationItem::user("read the notes"),
                ConversationItem::assistant("x".repeat(240_000)),
                tool_calls(&["pending"]),
                ConversationItem::tool_result("pending", "y".repeat(180_000)),
            ],
        )
        .await;
        Arc::get_mut(&mut actor).unwrap().compaction.compaction_mode = Default::default();
        let chat = &actor.chat_state_handle;
        let old_history = serde_json::to_value(chat.get_conversation().await).unwrap();
        let trigger = actor.check_auto_compact_needed().await.unwrap();
        let mut reply = server.expect_response_blocked(
            "summary under the old window",
            fuigo_test_support::InferenceRequestMatcher::auxiliary(
                fuigo_test_support::InferenceEndpoint::ChatCompletions,
            ),
            fuigo_test_support::ScriptedResponse::sse(
                fuigo_test_support::sse::chat_completion_script_exact(
                    &"Summary of prior work. ".repeat(30),
                    "test-model",
                ),
            ),
        );
        let mut config = actor.chat_state_handle.get_sampling_config().await.unwrap();
        let (result, ()) = tokio::join!(actor.run_auto_compaction(trigger, false), async {
            tokio::time::timeout(std::time::Duration::from_secs(5), reply.wait_blocked())
                .await
                .unwrap();
            config.context_window = std::num::NonZeroU64::new(32_000).unwrap();
            chat.update_sampling_config(config);
            reply.release();
        });
        let error = result.expect_err("the chat-state epoch rejects the stale candidate");
        assert!(
            crate::sampling::error::acp_error_message(&error)
                .contains("stale or cancelled compaction candidate")
        );
        reply.assert_satisfied();
        assert_eq!(
            serde_json::to_value(chat.get_conversation().await).unwrap(),
            old_history
        );
        await_fixture_observations(&actor).await;
        while let Ok(message) = observed.try_recv() {
            assert!(!matches!(
                message,
                PersistenceMsg::CompactionCheckpoint(_)
                    | PersistenceMsg::CompactionRequest(_)
                    | PersistenceMsg::CompactionSegment(_)
                    | PersistenceMsg::ReplaceChatHistory(_)
            ));
        }
        assert!(
            !actor.compaction.is_suppressed(),
            "a superseded attempt must not suppress auto-compaction"
        );
        let next = actor.check_auto_compact_needed().await.unwrap();
        assert_eq!(next.trigger.context_window, 32_000);
        actor.run_auto_compaction(next, false).await.unwrap();
        await_fixture_observations(&actor).await;
        assert!(
            std::iter::from_fn(|| observed.try_recv().ok())
                .any(|message| matches!(message, PersistenceMsg::CompactionSegment(_)))
        );
        assert!(
            fuigo_chat_state::estimate_request_tokens(&chat.get_conversation().await, &[])
                <= 32_000
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r381_pending_results_count_on_both_sides_of_validation() {
    with_compaction_test(async {
        let (actor, server, _observed) = compaction_actor(100_000, 25, vec![
            ConversationItem::system("sys"),
            ConversationItem::user("read the notes"),
            ConversationItem::assistant("x".repeat(72_000)),
            tool_calls(&["pending"]),
        ]).await;
        let chat = &actor.chat_state_handle;
        server.set_response("Summary of prior work. ".repeat(1500));
        chat.record_token_usage(18_000);
        chat.push_tool_result(ConversationItem::tool_result("pending", "y".repeat(48_000)));
        let trigger = actor.check_auto_compact_needed().await.unwrap();
        actor.run_auto_compaction(trigger, false).await.unwrap();
        assert!(chat.get_conversation().await.iter().any(|item| matches!(
            item, ConversationItem::ToolResult(r) if r.tool_call_id == "pending" && r.content.len() == 48_000
        )));
        let after = fuigo_chat_state::estimate_request_tokens(&chat.get_conversation().await, &[]);
        assert!((18_001..25_000).contains(&after), "retained request measures {after} tokens");
        assert!(!actor.compaction.is_suppressed(), "30K to about 21K is effective even though the previous report was 18K");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r381_retained_tool_results_fit_the_request() {
    use crate::session::goal_tracker::GoalTracker;
    with_compaction_test(async {
        let goal_dir = tempfile::tempdir().unwrap();
        for active_goal in [false, true] {
            let (actor, _server, _observed) = compaction_actor(16_000, 80, vec![
                ConversationItem::system("sys"),
                ConversationItem::user("read both files"),
                ConversationItem::assistant("I'll read them now."),
                tool_calls(&["first", "second"]),
            ]).await;
            if active_goal {
                actor.goal_harness_enabled.store(true, Relaxed);
                let mut tracker = GoalTracker::new(goal_dir.path().to_path_buf());
                tracker.create_goal(
                    "goal-fit".into(), "Review both files".into(), None, 0,
                    "2026-12-14T00:00:00Z".into(), None,
                );
                *actor.goal_tracker.lock() = tracker;
            }
            let chat = &actor.chat_state_handle;
            for id in ["first", "second"] {
                chat.push_tool_result(ConversationItem::tool_result(id, "y".repeat(48_000)));
            }
            let trigger = actor.check_auto_compact_needed().await.unwrap();
            chat.push_user_message(ConversationItem::user("Keep this request verbatim"));
            actor.run_auto_compaction(trigger, false).await.unwrap();
            let history = chat.get_conversation().await;
            if active_goal {
                assert!(history.iter().any(|item| matches!(item, ConversationItem::User(user)
                    if user.synthetic_reason == Some(fuigo_sampling_types::SyntheticReason::GoalSummary))));
            } else {
                assert!(history.iter().any(|item| item.text_content().contains("Keep this request verbatim")));
            }
            let estimated = fuigo_chat_state::estimate_request_tokens(&history, &[]);
            assert!(estimated <= 16_000, "retained exchange requires {estimated} tokens in a 16K window");
            assert!(history.windows(3).any(|run| matches!(run,
                [ConversationItem::Assistant(a), ConversationItem::ToolResult(first), ConversationItem::ToolResult(second)]
                    if a.tool_calls.iter().map(|call| call.id.as_ref()).eq(["first", "second"])
                        && first.tool_call_id == "first" && second.tool_call_id == "second"
                        && [first, second].iter().all(|r| r.content.contains("bytes to fit the compaction window"))
            )), "both shortened results must follow their owner in a contiguous run");
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r381_growth_rearms_ineffective_compaction() {
    with_compaction_test(async {
        let (actor, _server, _observed) = compaction_actor(
            40_000,
            80,
            vec![
                ConversationItem::system("x".repeat(132_000)),
                ConversationItem::user("read the notes"),
                ConversationItem::assistant("summary"),
            ],
        )
        .await;
        let trigger = actor.check_auto_compact_needed().await.unwrap();
        actor.run_auto_compaction(trigger, false).await.unwrap();
        assert!(
            actor.compaction.is_suppressed(),
            "over-threshold output must suppress immediate retries"
        );
        assert!(actor.check_auto_compact_needed().await.is_none());
        actor
            .chat_state_handle
            .push_user_message(ConversationItem::user("z".repeat(16_000)));
        let trigger = actor
            .check_auto_compact_needed()
            .await
            .expect("growth must rearm compaction in the same prompt");
        actor.run_auto_compaction(trigger, false).await.unwrap();
    })
    .await;
}

/// Everything after the last sampled assistant turn that the model has not read, as `unseen` builds it.
async fn r414_compact(
    window: u64,
    unseen: impl FnOnce(&fuigo_chat_state::ChatStateHandle),
    lossy_input: bool,
) -> (
    Arc<SessionActor>,
    mpsc::UnboundedReceiver<PersistenceMsg>,
    Result<(), acp::Error>,
) {
    let (actor, _server, observed) = compaction_actor(
        window,
        20,
        vec![
            ConversationItem::system("sys"),
            ConversationItem::user("edit the files"),
            tool_calls(&["pending"]),
        ],
    )
    .await;
    unseen(&actor.chat_state_handle);
    let trigger = actor
        .check_auto_compact_needed()
        .await
        .expect("the batch crossed the threshold");
    let result = actor.run_auto_compaction(trigger, lossy_input).await;
    (actor, observed, result)
}

fn r414_json(item: &ConversationItem) -> serde_json::Value {
    serde_json::to_value(item).unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn r414_drained_interjection_survives_auto_compaction() {
    with_compaction_test(async {
        for image in [false, true] {
            let mut correction = ConversationItem::interjection("<user_query>Stop editing, review only</user_query>");
            if image {
                correction.add_image("data:image/png;base64,AAAA");
            }
            let (actor, _observed, result) = r414_compact(100_000, |chat| {
                chat.push_tool_result(ConversationItem::tool_result("pending", "y".repeat(100_000)));
                chat.try_push_user_messages_batch(vec![correction.clone()]).unwrap();
            }, false).await;
            result.unwrap();
            let history = actor.chat_state_handle.get_conversation().await;
            let result_at = history.iter().position(|item| matches!(item, ConversationItem::ToolResult(r) if r.tool_call_id == "pending"));
            let correction_at = history.iter().position(|item| r414_json(item) == r414_json(&correction));
            assert!(result_at.is_some() && correction_at > result_at, "image {image}: the correction follows its batch");
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r414_extracted_tool_image_keeps_its_carrier() {
    with_compaction_test(async {
        let mut carrier = ConversationItem::system_reminder("[Image extracted from tool result above]");
        carrier.add_image("data:image/png;base64,AAAA");
        let (actor, _observed, result) = r414_compact(100_000, |chat| {
            let text = format!("{}\n[image content will be provided separately]", "y".repeat(100_000));
            chat.push_tool_result(ConversationItem::tool_result("pending", text));
            chat.push_user_message(carrier.clone());
        }, false).await;
        result.unwrap();
        let history = actor.chat_state_handle.get_conversation().await;
        assert!(history.windows(2).any(|run| matches!(&run[0], ConversationItem::ToolResult(r) if r.tool_call_id == "pending")
            && r414_json(&run[1]) == r414_json(&carrier)), "the separate image follows the result that promised it");
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r414_message_too_large_to_fit_aborts_with_history_unchanged() {
    with_compaction_test(async {
        let (actor, mut observed, result) = r414_compact(16_000, |chat| {
            chat.push_tool_result(ConversationItem::tool_result("pending", "y".repeat(48_000)));
            chat.push_user_message(ConversationItem::interjection("z".repeat(56_000)));
        }, false).await;
        let history = actor.chat_state_handle.get_conversation().await;
        result.expect_err("the correction cannot fit beside the summary");
        assert!(history.iter().any(|item| matches!(item, ConversationItem::User(u)
            if u.synthetic_reason == Some(fuigo_sampling_types::SyntheticReason::Interjection) && item.text_content().len() == 56_000)));
        assert!(history.iter().any(|item| matches!(item, ConversationItem::ToolResult(r) if r.content.len() == 48_000)));
        assert_eq!(history.len(), 5, "nothing was replaced");
        await_fixture_observations(&actor).await;
        while let Ok(message) = observed.try_recv() {
            assert!(!matches!(message, PersistenceMsg::CompactionCheckpoint(_) | PersistenceMsg::ReplaceChatHistory(_)));
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r414_lossy_input_still_carries_the_unseen_correction() {
    with_compaction_test(async {
        let correction =
            ConversationItem::interjection("<user_query>Stop editing, review only</user_query>");
        let (actor, _observed, result) = r414_compact(
            100_000,
            |chat| {
                chat.push_tool_result(ConversationItem::tool_result(
                    "pending",
                    "y".repeat(100_000),
                ));
                chat.push_user_message(correction.clone());
            },
            true,
        )
        .await;
        result.unwrap();
        let history = actor.chat_state_handle.get_conversation().await;
        assert!(
            history
                .iter()
                .any(|item| r414_json(item) == r414_json(&correction))
        );
        assert!(
            !history
                .iter()
                .any(|item| matches!(item, ConversationItem::ToolResult(_))),
            "tool output stays out"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r414_peer_message_in_the_tail_keeps_the_markers_last() {
    with_compaction_test(async {
        let peer =
            ConversationItem::peer_message("<peer_message>please check the logs</peer_message>");
        let (actor, _observed, result) = r414_compact(
            100_000,
            |chat| {
                chat.push_tool_result(ConversationItem::tool_result(
                    "pending",
                    "y".repeat(100_000),
                ));
                chat.push_user_message(peer.clone());
                chat.push_user_message(ConversationItem::peer_influence_marker(false));
            },
            false,
        )
        .await;
        result.unwrap();
        let history = actor.chat_state_handle.get_conversation().await;
        let peer_at = history
            .iter()
            .position(|item| r414_json(item) == r414_json(&peer))
            .expect("the peer message is kept");
        assert!(
            history[peer_at + 1..]
                .iter()
                .all(ConversationItem::is_peer_influence_marker),
            "markers come last"
        );
        assert!(
            !fuigo_sampling_types::history_is_peer_influenced(&history),
            "the cleared state survives"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r414_credential_change_makes_a_failed_summary_stale() {
    with_compaction_test(async {
        let (actor, server, mut observed) = compaction_actor(
            100_000,
            20,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("edit the files"),
                tool_calls(&["pending"]),
                ConversationItem::tool_result("pending", "y".repeat(100_000)),
            ],
        )
        .await;
        let chat = &actor.chat_state_handle;
        let trigger = actor.check_auto_compact_needed().await.unwrap();
        let mut reply = server.expect_response_blocked(
            "summary refused after a credential change",
            fuigo_test_support::InferenceRequestMatcher::auxiliary(
                fuigo_test_support::InferenceEndpoint::ChatCompletions,
            ),
            fuigo_test_support::ScriptedResponse::json(
                400,
                serde_json::json!({"error": {"message": "invalid request"}}),
            ),
        );
        let (result, ()) = tokio::join!(actor.run_auto_compaction(trigger, false), async {
            tokio::time::timeout(std::time::Duration::from_secs(5), reply.wait_blocked())
                .await
                .unwrap();
            let mut credentials = chat.get_credentials().await;
            credentials.api_key = Some("rotated-test-key".into());
            chat.update_credentials(credentials);
            reply.release();
        });
        result.expect_err("the summary failed");
        assert!(
            !actor.compaction.is_suppressed(),
            "a stale failure must not suppress auto-compaction"
        );
        await_fixture_observations(&actor).await;
        while let Ok(message) = observed.try_recv() {
            assert!(
                !matches!(message, PersistenceMsg::CompactionRequest(_)),
                "a stale failure saves no request"
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn r414_trimming_route_shortens_results_below_the_trim_limit() {
    const WINDOW: u64 = 500_000;
    const MODEL: &str = "kimi-k2-6";
    with_compaction_test(async {
        let _env = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
        let (gateway, _) = mpsc::unbounded_channel();
        let (persistence, _observed) = mpsc::unbounded_channel();
        let mut actor = create_test_actor(0, WINDOW, 80, gateway, persistence).await;
        actor.compaction.verbatim_input = false;
        let server = fuigo_test_support::MockInferenceServer::start()
            .await
            .unwrap();
        server.set_response("Summary of prior work. ".repeat(30));
        assert!(fuigo_extra_ca::fluxrouter::set_flux_forwarder(
            &server.url()
        ));
        actor.models_manager = manager_with(&[(MODEL, WINDOW)], None, |info| {
            info.base_url = server.url()
        });
        let chat = &actor.chat_state_handle;
        let mut config = chat.get_sampling_config().await.unwrap();
        config.base_url = server.url();
        config.model = MODEL.into();
        chat.update_sampling_config(config);
        chat.replace_conversation(vec![
            ConversationItem::system("sys"),
            ConversationItem::user("read both logs"),
            tool_calls(&["first", "second"]),
        ]);
        let actor = Arc::new(actor);
        let chat = &actor.chat_state_handle;
        // 430K tokens of results.
        for id in ["first", "second"] {
            chat.push_tool_result(ConversationItem::tool_result(id, "y".repeat(860_000)));
        }
        let settings = actor.compaction_sampling_snapshot().await.unwrap();
        assert!(settings.flux_trims, "the route trims above 85%");
        let trigger = actor.check_auto_compact_needed().await.unwrap();
        actor.run_auto_compaction(trigger, false).await.unwrap();
        let history = chat.get_conversation_for_model().await;
        let estimated = fuigo_chat_state::estimate_request_tokens(&history, &[]);
        assert!(
            estimated < WINDOW * 85 / 100,
            "the request measures {estimated} tokens, above the trim limit"
        );
        assert!(
            history
                .iter()
                .filter(|item| matches!(item, ConversationItem::ToolResult(r)
            if r.content.contains("bytes to fit the compaction window")))
                .count()
                == 2
        );
    })
    .await;
}

/// The size refusal holds only until the history or the window changes. More unread text keeps it (it
/// still cannot fit); a rewind that removes the oversized message lifts it, and automatic compaction works again.
#[tokio::test(flavor = "current_thread")]
async fn r436_size_refusal_lifts_after_a_rewind_removes_the_oversized_message() {
    use crate::session::compaction_config::SUPPRESS_STICKY;
    with_compaction_test(async {
        let (actor, server, _observed) = compaction_actor(
            16_000,
            20,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("edit the files"),
                tool_calls(&["read"]),
                ConversationItem::tool_result("read", "y".repeat(48_000)),
                ConversationItem::assistant("read it"),
            ],
        )
        .await;
        let chat = &actor.chat_state_handle;
        while chat.get_prompt_index().await < 1 {
            chat.increment_prompt_index();
        }
        // A message the model has not read, too large to fit beside any summary.
        chat.push_user_message(ConversationItem::interjection("z".repeat(56_000)));
        chat.increment_prompt_index();
        let trigger = actor
            .check_auto_compact_needed()
            .await
            .expect("the message crossed the threshold");
        actor
            .run_auto_compaction(trigger, false)
            .await
            .expect_err("the message cannot fit beside a summary");
        assert_eq!(server.request_count(), 0, "no summary was paid for");
        assert_eq!(
            actor.compaction.auto_compact_suppressed.load(Relaxed),
            SUPPRESS_STICKY
        );
        // More unread text cannot make it fit: still refused, nothing paid.
        chat.push_user_message(ConversationItem::interjection("w".repeat(4_000)));
        assert!(actor.check_auto_compact_needed().await.is_none());
        assert_eq!(server.request_count(), 0);
        // The user rewinds to before the message.
        chat.truncate_to_prompt_index(1).await;
        assert!(
            !chat
                .get_conversation()
                .await
                .iter()
                .any(|item| item.text_content().contains("zzzz")),
            "the rewind removed the message"
        );
        let trigger = actor
            .check_auto_compact_needed()
            .await
            .expect("automatic compaction works again after the rewind");
        assert!(!actor.compaction.is_suppressed());
        actor
            .run_auto_compaction(trigger, false)
            .await
            .expect("the history compacts");
        assert!(server.request_count() > 0);
    })
    .await;
}

/// R-414 NOTEs 2 and 3: message text that cannot fit stops the attempt before any summary is paid for, with a suppression
/// that promises no retry; the turn goes on with the history unchanged, and the overflow path ends it without compacting.
#[tokio::test(flavor = "current_thread")]
async fn r414_message_too_large_stops_before_the_summary_and_the_overflow_path_ends_the_turn() {
    use crate::session::compaction_config::SUPPRESS_STICKY;
    with_compaction_test(async {
        let (actor, server, _observed) = compaction_actor(
            16_000,
            20,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("edit the files"),
                tool_calls(&["pending"]),
            ],
        )
        .await;
        let chat = &actor.chat_state_handle;
        chat.push_tool_result(ConversationItem::tool_result("pending", "y".repeat(48_000)));
        chat.push_user_message(ConversationItem::interjection("z".repeat(56_000)));
        let before = serde_json::to_value(chat.get_conversation_for_model().await).unwrap();
        let trigger = actor
            .check_auto_compact_needed()
            .await
            .expect("the batch crossed the threshold");
        actor
            .run_auto_compaction(trigger, false)
            .await
            .expect_err("the correction cannot fit beside a summary");
        assert_eq!(server.request_count(), 0, "no summary was paid for");
        assert_eq!(
            actor.compaction.auto_compact_suppressed.load(Relaxed),
            SUPPRESS_STICKY,
            "a retry on the next prompt cannot work, so none is set up"
        );
        let sent = serde_json::to_value(chat.get_conversation_for_model().await).unwrap();
        assert_eq!(
            sent, before,
            "the request goes out with the history unchanged"
        );
        let result = actor
            .handle_sampling_failure(
                context_length_error_without_metadata(),
                0,
                transient_state(0, true),
                false,
                TurnParkState::Fresh,
            )
            .await;
        assert!(result.is_err(), "the overflow path ends the turn");
        assert_eq!(server.request_count(), 0, "and does not compact again");
        let after = serde_json::to_value(chat.get_conversation_for_model().await).unwrap();
        assert_eq!(after, before);
    })
    .await;
}

/// REVIEW-2 (13): the message text alone fits beside the summary, but with the truncation marker every tool result keeps
/// it does not. The check before the summary uses the fitter's own minimum, so nothing is paid for and the history stays.
#[tokio::test(flavor = "current_thread")]
async fn the_fitters_minimum_is_checked_before_the_summary_is_paid() {
    use crate::session::compaction_config::SUPPRESS_STICKY;
    with_compaction_test(async {
        let ids: Vec<String> = (0..60).map(|i| format!("call{i}")).collect();
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let (actor, server, _observed) = compaction_actor(
            16_000,
            20,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("edit the files"),
                tool_calls(&id_refs),
            ],
        )
        .await;
        let (settings, _) = actor.compaction_pressure().await.expect("a model");
        let room =
            settings.request_limit.min(settings.summary_limit) - super::POST_FIT_HEADROOM_TOKENS;
        let chat = &actor.chat_state_handle;
        for id in &ids {
            chat.push_tool_result(ConversationItem::tool_result(id, "y".repeat(400)));
        }
        // 400 tokens under the room as text; the 60 markers alone need about 1,200 more.
        let text_tokens = room - 400;
        let correction = ConversationItem::interjection(
            "z".repeat((text_tokens * fuigo_token_estimation::BYTES_PER_TOKEN) as usize),
        );
        chat.push_user_message(correction);
        let tail = fuigo_chat_state::compaction_utils::unseen_tail(
            &chat.get_conversation().await,
            false,
            None,
        );
        assert!(
            fuigo_chat_state::compaction_utils::unseen_tail_min_tokens(&tail) > room,
            "premise: the fitter's minimum is over the room"
        );
        let before = serde_json::to_value(chat.get_conversation_for_model().await).unwrap();
        let trigger = actor
            .check_auto_compact_needed()
            .await
            .expect("the batch crossed the threshold");
        actor
            .run_auto_compaction(trigger, false)
            .await
            .expect_err("the tail cannot fit beside a summary");
        assert_eq!(server.request_count(), 0, "no summary was paid for");
        assert_eq!(
            actor.compaction.auto_compact_suppressed.load(Relaxed),
            SUPPRESS_STICKY
        );
        let after = serde_json::to_value(chat.get_conversation_for_model().await).unwrap();
        assert_eq!(after, before, "the history is unchanged");
    })
    .await;
}

/// R-436 (Grok review, item 13): the room before the paid second pass counts the system message the compacted history
/// will carry, as the fit after it does, so a tail that the fit would refuse for the system message alone is refused
/// before anything is paid.
#[tokio::test(flavor = "current_thread")]
async fn the_room_before_the_summary_counts_the_system_message() {
    use crate::session::compaction_config::SUPPRESS_STICKY;
    with_compaction_test(async {
        // About 3,000 tokens of system message.
        let system = "s".repeat(3_000 * fuigo_token_estimation::BYTES_PER_TOKEN as usize);
        let (actor, server, _observed) = compaction_actor(
            16_000,
            20,
            vec![
                ConversationItem::system(system),
                ConversationItem::user("edit the files"),
                ConversationItem::assistant("done"),
            ],
        )
        .await;
        let (settings, _) = actor.compaction_pressure().await.expect("a model");
        let room =
            settings.request_limit.min(settings.summary_limit) - super::POST_FIT_HEADROOM_TOKENS;
        let chat = &actor.chat_state_handle;
        // Under the room without the system message, over it with the system message.
        let text_tokens = room - 1_500;
        chat.push_user_message(ConversationItem::interjection(
            "z".repeat((text_tokens * fuigo_token_estimation::BYTES_PER_TOKEN) as usize),
        ));
        let before = serde_json::to_value(chat.get_conversation_for_model().await).unwrap();
        let trigger = actor
            .check_auto_compact_needed()
            .await
            .expect("the history crossed the threshold");
        actor
            .run_auto_compaction(trigger, false)
            .await
            .expect_err("the tail cannot fit beside the system message and a summary");
        assert_eq!(server.request_count(), 0, "no summary was paid for");
        assert_eq!(
            actor.compaction.auto_compact_suppressed.load(Relaxed),
            SUPPRESS_STICKY
        );
        let after = serde_json::to_value(chat.get_conversation_for_model().await).unwrap();
        assert_eq!(after, before, "the history is unchanged");
    })
    .await;
}

/// Gives the model a `max_request_bytes` the way the config or an embedding app does (`None` removes it).
async fn set_request_limit(actor: &SessionActor, limit: Option<u64>) {
    let chat = &actor.chat_state_handle;
    let mut config = chat.get_sampling_config().await.unwrap();
    config.max_request_bytes = limit.and_then(std::num::NonZeroU64::new);
    chat.update_sampling_config(config);
}

async fn text_request_bytes(actor: &SessionActor) -> u64 {
    fuigo_chat_state::estimate_text_request_bytes(
        &actor.chat_state_handle.get_conversation_for_model().await,
        &actor.side_call_tool_specs().await,
    )
}

#[tokio::test(flavor = "current_thread")]
async fn growing_text_chat_compacts_before_passing_the_request_size_limit() {
    with_compaction_test(async {
        let (actor, _server, _observed) = compaction_actor(
            2_000_000,
            80,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("start"),
            ],
        )
        .await;
        set_request_limit(&actor, Some(200_000)).await;
        let mut compactions = 0;
        for turn in 0..40 {
            actor
                .chat_state_handle
                .push_user_message(ConversationItem::user(format!(
                    "{turn} {}",
                    "q".repeat(12_000)
                )));
            if let Some(trigger) = actor.check_auto_compact_needed().await {
                compactions += 1;
                actor.run_auto_compaction(trigger, false).await.unwrap();
            }
            let bytes = text_request_bytes(&actor).await;
            assert!(
                bytes < 200_000,
                "turn {turn}: {bytes} bytes would pass the limit"
            );
            actor
                .chat_state_handle
                .push_assistant_response(ConversationItem::assistant("a".repeat(12_000)));
        }
        assert!(
            compactions >= 2,
            "480 KB of text went through a 200 KB limit with {compactions} compactions"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn no_request_size_limit_leaves_compaction_to_the_window() {
    with_compaction_test(async {
        let (actor, _server, _observed) = compaction_actor(
            2_000_000,
            80,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("q".repeat(300_000)),
            ],
        )
        .await;
        assert!(
            actor.check_auto_compact_needed().await.is_none(),
            "no limit: nothing changes"
        );
        set_request_limit(&actor, Some(200_000)).await;
        assert!(
            actor.check_auto_compact_needed().await.is_some(),
            "the same text passes a configured limit"
        );
    })
    .await;
}

/// Runs the pre-sampling check and the compaction it asks for; true when one ran.
async fn compact_if_due(actor: &std::sync::Arc<SessionActor>) -> bool {
    let Some(trigger) = actor.check_auto_compact_needed().await else {
        return false;
    };
    actor.run_auto_compaction(trigger, false).await.unwrap();
    true
}

/// One more prompt of `bytes` and its short answer.
fn push_exchange(actor: &SessionActor, bytes: usize) {
    let chat = &actor.chat_state_handle;
    chat.push_user_message(ConversationItem::user("q".repeat(bytes)));
    chat.push_assistant_response(ConversationItem::assistant("ok"));
}

#[tokio::test(flavor = "current_thread")]
async fn request_size_limit_compacts_once_when_the_fixed_parts_are_already_over() {
    with_compaction_test(async {
        let (actor, _server, _observed) = compaction_actor(
            2_000_000,
            80,
            vec![
                ConversationItem::system("x".repeat(170_000)),
                ConversationItem::user("start"),
                ConversationItem::assistant("noted"),
            ],
        )
        .await;
        set_request_limit(&actor, Some(200_000)).await;
        assert!(compact_if_due(&actor).await);
        assert!(
            text_request_bytes(&actor).await >= 160_000,
            "the system prompt alone is over the threshold"
        );
        for turn in 0..3 {
            push_exchange(&actor, 2_000);
            assert!(
                !compact_if_due(&actor).await,
                "turn {turn}: no second compaction"
            );
        }
        // A tenth of the threshold (16,000 bytes) of growth allows one more.
        push_exchange(&actor, 20_000);
        assert!(compact_if_due(&actor).await);
        push_exchange(&actor, 2_000);
        assert!(!compact_if_due(&actor).await);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn request_size_limit_compacts_again_only_after_the_request_has_grown() {
    with_compaction_test(async {
        let (actor, _server, _observed) = compaction_actor(
            2_000_000,
            80,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("q".repeat(190_000)),
            ],
        )
        .await;
        set_request_limit(&actor, Some(200_000)).await;
        assert!(compact_if_due(&actor).await);
        assert!(
            text_request_bytes(&actor).await >= 160_000,
            "the message being answered is kept whole"
        );
        assert!(!compact_if_due(&actor).await, "nothing changed");
        actor
            .chat_state_handle
            .push_assistant_response(ConversationItem::assistant("read it"));
        assert!(!compact_if_due(&actor).await, "a short reply is no growth");
        push_exchange(&actor, 20_000);
        assert!(compact_if_due(&actor).await);
        assert!(text_request_bytes(&actor).await < 160_000);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_large_paste_followed_by_a_tool_call_is_compacted_once_the_chat_has_grown() {
    with_compaction_test(async {
        let (actor, _server, _observed) = compaction_actor(
            2_000_000,
            80,
            vec![
                ConversationItem::system("sys"),
                ConversationItem::user("start"),
                ConversationItem::assistant("noted"),
                ConversationItem::user("q".repeat(190_000)),
                ConversationItem::assistant_tool_calls(vec![fuigo_sampling_types::ToolCall {
                    id: "call_paste".into(),
                    name: "read_file".to_string(),
                    arguments: "{}".into(),
                }]),
                ConversationItem::tool_result("call_paste", "short"),
            ],
        )
        .await;
        set_request_limit(&actor, Some(200_000)).await;
        assert!(compact_if_due(&actor).await);
        actor
            .chat_state_handle
            .push_assistant_response(ConversationItem::assistant("done"));
        push_exchange(&actor, 20_000);
        assert!(compact_if_due(&actor).await, "the chat has grown");
        assert!(text_request_bytes(&actor).await < 160_000);
    })
    .await;
}

/// An hourly limit is not "out of credits": the notice names the limit and the wait, and a spent balance still says credits.
#[test]
fn suppression_notice_for_a_time_limit_is_not_a_credit_message() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    let upstream = fuigo_sampling_types::error::UpstreamError {
        http_status: Some(429),
        retry_after_s: Some(2700),
        ..Default::default()
    };
    let limit = SessionActor::suppress_notification_for(
        SuppressReason::CreditBlock,
        "compact failed: usage limit reached",
        &upstream,
    );
    assert!(!limit.contains("credits"), "{limit}");
    assert!(
        limit.contains("usage limit") && limit.contains("45 minutes"),
        "{limit}"
    );
    let no_wait = SessionActor::suppress_notification_for(
        SuppressReason::CreditBlock,
        "compact failed: usage limit reached",
        &Default::default(),
    );
    assert!(
        no_wait.contains("usage limit") && !no_wait.contains("Try again"),
        "{no_wait}"
    );
    let balance = SessionActor::suppress_notification_for(
        SuppressReason::CreditBlock,
        "compact failed: out of credits",
        &upstream,
    );
    assert!(balance.contains("Add credits"), "{balance}");
}

/// A refused question that never got an answer drops out of the next summary: the result and the model are told.
#[tokio::test(flavor = "current_thread")]
async fn an_unanswered_message_missing_from_the_summary_is_reported() {
    with_compaction_test(async {
        for (answered, words, expected) in [
            (false, 140_000, vec!["history", "unansweredMessage"]),
            (true, 140_000, vec!["history"]),
            (false, 60_000, vec![]),
        ] {
            let mut history = vec![
                ConversationItem::system("sys"),
                ConversationItem::user("word ".repeat(words)),
            ];
            if answered {
                history.push(ConversationItem::assistant("done"));
            }
            let mut question = ConversationItem::user("And now?");
            question.add_image("data:image/png;base64,AAAA");
            history.push(question);
            let (actor, _server, _observed) = compaction_actor(200_000, 20, history).await;
            let trigger = actor.check_auto_compact_needed().await.unwrap();
            actor
                .compaction
                .left_out
                .borrow_mut()
                .insert("questionImages");
            actor.run_auto_compaction(trigger, true).await.unwrap();
            let left_out: Vec<_> = actor.compaction.left_out.take().into_iter().collect();
            assert_eq!(left_out, expected, "answered {answered}, {words} words");
            let text: String = actor
                .chat_state_handle
                .get_conversation()
                .await
                .iter()
                .map(ConversationItem::text_content)
                .collect();
            assert!(text.contains("And now?"));
            assert_eq!(text.contains("never got an answer"), left_out.len() == 2);
        }
    })
    .await;
}

async fn switch_actor_fixture(
    storage: &crate::session::storage::JsonlStorageAdapter,
    gateway: mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
) -> (
    Arc<SessionActor>,
    crate::session::persistence::ActorGuard,
    Vec<ConversationItem>,
) {
    use crate::session::storage::StorageAdapter;
    let (unused, _rx) = mpsc::unbounded_channel();
    let mut actor = create_test_actor(0, 200_000, 85, gateway, unused).await;
    actor.session_info.id = acp::SessionId::new(uuid::Uuid::new_v4().to_string());
    actor.startup_hints.inherited_prefix_len = Some(3);
    let history = vec![
        ConversationItem::system("Follow the workspace instructions."),
        ConversationItem::user("Read the notes."),
        ConversationItem::assistant("I found the notes."),
        ConversationItem::user("Find the latest approval."),
    ];
    storage
        .init_session(&actor.session_info, acp::ModelId::new("test"))
        .await
        .unwrap();
    storage
        .replace_chat_history(&actor.session_info, &history)
        .await
        .unwrap();
    let mut snapshot = actor.chat_state_handle.snapshot().await.unwrap();
    snapshot.conversation = history.clone();
    actor.chat_state_handle.restore_snapshot(snapshot);
    let persistence = crate::session::persistence::test_session_persistence(
        actor.session_info.clone(),
        Arc::new(storage.clone()),
    );
    actor.notifications.persistence_tx = persistence.handle.tx.clone();
    (Arc::new(actor), persistence, history)
}

fn chat_switch_target(
    server: &fuigo_test_support::MockInferenceServer,
) -> fuigo_sampler::SamplerConfig {
    fuigo_sampler::SamplerConfig {
        api_backend: fuigo_sampling_types::ApiBackend::ChatCompletions,
        ..switch_target_config("target-model", server.url())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn family_switch_deadline_cuts_an_in_progress_summary() {
    use crate::agent::credential_scrub::SwitchControl;
    use crate::session::storage::JsonlStorageAdapter;
    use fuigo_test_support::{
        InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
    };
    use std::time::Duration;

    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
            let (gateway, _rx) = mpsc::unbounded_channel();
            let (actor, persistence, original) = switch_actor_fixture(&storage, gateway).await;
            let server = MockInferenceServer::start().await.unwrap();
            let mut events = fuigo_test_support::sse::chat_completion_script_exact(
                "The notes have one confirmed approval.",
                "target-model",
            );
            events.truncate(2);
            let mut summary = server.expect_response_blocked(
                "slow summary",
                InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
                ScriptedResponse::sse(events),
            );
            let control = SwitchControl::for_test(&actor.session_info.id);
            let change = actor.handle_set_session_model(
                chat_switch_target(&server),
                false,
                true,
                true,
                false,
                85.into(),
                Default::default(),
                None,
                Some(control),
            );
            tokio::pin!(change);
            tokio::select! {
                result = &mut change => panic!("summary ended before streaming: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(10), summary.wait_blocked()) => {
                    result.expect("the first summary chunk reached the stream");
                }
            }
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(300)).await;
            let error = change.await.unwrap_err();
            tokio::time::resume();
            summary.release();
            assert_eq!(error.data.as_ref().unwrap()["code"], "model_switch_summary");
            assert!(
                error.message.contains("timed out after five minutes"),
                "{error:?}"
            );
            assert_eq!(
                actor
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap()
                    .model,
                "test"
            );
            assert_eq!(
                serde_json::to_value(actor.chat_state_handle.get_conversation().await).unwrap(),
                serde_json::to_value(&original).unwrap(),
            );
            assert_eq!(
                serde_json::to_value(
                    storage
                        .load_chat_history_from_dir(dir.path(), None)
                        .unwrap()
                )
                .unwrap(),
                serde_json::to_value(original).unwrap(),
            );
            persistence.stop().await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn stopping_a_switch_with_locked_usage_keeps_the_live_bill() {
    use crate::agent::credential_scrub::SwitchControl;
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
    use fuigo_test_support::{
        InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
    };

    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf());
            let (gateway, _rx) = mpsc::unbounded_channel();
            let (actor, persistence, _) = switch_actor_fixture(&storage, gateway).await;
            let lock = std::fs::File::create(dir.path().join("usage.json.lock")).unwrap();
            fs2::FileExt::lock_exclusive(&lock).unwrap();
            let server = MockInferenceServer::start().await.unwrap();
            let text =
                "The notes contain a confirmed approval, and the user wants its date and author. "
                    .repeat(9);
            let summary = server.expect_response(
                "complete summary with locked usage",
                InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
                ScriptedResponse::sse(fuigo_test_support::sse::chat_completion_script_exact(
                    &text,
                    "target-model",
                )),
            );
            let control = SwitchControl::for_test(&actor.session_info.id);
            let change = actor.handle_set_session_model(
                chat_switch_target(&server),
                false,
                true,
                true,
                false,
                85.into(),
                Default::default(),
                None,
                Some(control.clone()),
            );
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                let (outcome, ()) = tokio::join!(change, async {
                    while !control.billing.lock().unwrap().settled {
                        tokio::task::yield_now().await;
                    }
                    control.stop();
                });
                outcome
            })
            .await;
            drop(lock);
            let error = result
                .expect("Stop must settle with the usage file locked")
                .unwrap_err();
            assert!(error.message.contains("cancelled"), "{error:?}");
            summary.assert_satisfied();
            assert!(
                storage
                    .read_usage(&actor.session_info)
                    .await
                    .unwrap()
                    .is_none()
            );
            let live = actor
                .chat_state_handle
                .try_get_session_usage()
                .await
                .unwrap();
            assert_eq!(live.by_model["target-model"].input_tokens, 10);
            assert!(
                control
                    .billing
                    .lock()
                    .unwrap()
                    .reply
                    .as_ref()
                    .unwrap()
                    .usage_is_incomplete
            );
            persistence.stop().await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_committed_summary_with_a_save_error_still_installs_the_target() {
    use crate::agent::credential_scrub::SwitchControl;
    use crate::session::storage::{JsonlStorageAdapter, StorageAdapter};
    use fuigo_test_support::{
        InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
    };

    tokio::task::LocalSet::new()
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let updates = dir.path().join("updates.jsonl");
            let probing_updates = updates.clone();
            let storage = JsonlStorageAdapter::with_explicit_session_dir(dir.path().to_path_buf())
                .with_file_sync_probe(move || {
                    if std::fs::read_to_string(&probing_updates)
                        .is_ok_and(|text| text.contains("compaction_checkpoint"))
                    {
                        Err(std::io::Error::other(
                            "could not sync the saved checkpoint marker",
                        ))
                    } else {
                        Ok(())
                    }
                });
            let (gateway, mut rx) = mpsc::unbounded_channel();
            let (actor, persistence, _) = switch_actor_fixture(&storage, gateway).await;
            let server = MockInferenceServer::start().await.unwrap();
            let text =
                "The notes contain a confirmed approval, and the user wants its date and author. "
                    .repeat(9);
            let summary = server.expect_response(
                "complete summary before save warning",
                InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
                ScriptedResponse::sse(fuigo_test_support::sse::chat_completion_script_exact(
                    &text,
                    "target-model",
                )),
            );
            let result = actor
                .handle_set_session_model(
                    chat_switch_target(&server),
                    false,
                    true,
                    true,
                    false,
                    85.into(),
                    Default::default(),
                    None,
                    Some(SwitchControl::for_test(&actor.session_info.id)),
                )
                .await
                .unwrap();
            summary.assert_satisfied();
            assert_eq!(result.0.as_ref(), "target-model");
            assert_eq!(
                actor
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap()
                    .model,
                "target-model"
            );
            assert_eq!(
                storage
                    .load_summary(&actor.session_info)
                    .await
                    .unwrap()
                    .current_model_id
                    .0
                    .as_ref(),
                "target-model"
            );
            assert!(actor.compaction.prefix_released.load(Relaxed));
            let projection = storage
                .unapplied_compaction_projection(&actor.session_info)
                .await
                .unwrap();
            assert!(
                projection
                    .iter()
                    .any(|item| item.text_content().contains("confirmed approval"))
            );
            let mut warned = false;
            while let Ok(message) = rx.try_recv() {
                if let fuigo_acp_lib::AcpClientMessage::SessionNotification(frame) = message
                    && let acp::SessionUpdate::AgentMessageChunk(chunk) = frame.request.update
                    && let acp::ContentBlock::Text(text) = chunk.content
                    && text
                        .text
                        .contains("saving its history summary reported an error")
                {
                    warned = true;
                }
            }
            assert!(warned, "the host must see the save warning");
            persistence.stop().await;
        })
        .await;
}
