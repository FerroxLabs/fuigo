#![cfg_attr(rustfmt, rustfmt::skip)]
use super::*;
use crate::session::SessionThread;
use super::spawn::{
    inject_subagent_completed_prompt, join_worker_task, present_child_completion,
    should_auto_wake_subagent, will_wake_for, AutoWakeInputs, InjectParams,
};
use super::prompt_turn_receipt::{
    PromptTurnReceiptDisposition, PromptTurnSettlementInput,
    reduce_prompt_turn_settlement,
};
use super::attempt_runner::{
    OneTurnAttemptInput, canonical_total_tokens, record_subagent_usage,
    run_one_turn_attempt, usage_is_incomplete,
};
use super::handle_request::{
    CHILD_ACTOR_ACK_TIMEOUT, PARENT_ACK_TIMEOUT, child_actor_query,
    mark_child_usage_not_applied_with_fallback, reparent_surviving_child_tasks,
    resolve_child_model, take_child_streaming_partial, take_child_turn_messages,
};
use crate::test_support::lsp_runtime::{ctx_with_toggle, test_gateway_with_receiver};
use fuigo_subagent_resolution::resolve_effective_overrides;
use fuigo_tools::implementations::fuigo_build::task::coordinator::{
    ChildCompletion, CompletionDisposition,
};
#[test]
fn canonical_total_tokens_does_not_double_count_reasoning() {
    let totals = fuigo_chat_state::UsageTotals {
        input_tokens: 100,
        output_tokens: 40,
        reasoning_tokens: 25,
        ..Default::default()
    };
    assert_eq!(canonical_total_tokens(&totals), 140);
}
#[test]
fn cancellation_makes_an_otherwise_complete_usage_snapshot_incomplete() {
    assert!(usage_is_incomplete(false, true));
    assert!(!usage_is_incomplete(false, false));
    assert!(usage_is_incomplete(true, false));
}
#[tokio::test]
async fn usage_ack_precedes_terminal_presentation() {
    let mut ctx = ctx_with_toggle(HashMap::new());
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    ctx.parent_cmd_tx = Some(parent_cmd_tx);
    let by_model = vec![(
            "test-model".to_string(),
            fuigo_chat_state::UsageTotals {
                input_tokens: 10,
                output_tokens: 4,
                ..Default::default()
            },
        )];
    let mut fold = Box::pin(
        record_subagent_usage(
            ctx.parent_cmd_tx.as_ref(),
            Some(by_model),
            Some("parent-prompt".to_string()),
            false,
        ),
    );
    let command = tokio::select! {
            command = parent_cmd_rx.recv() => command.expect("usage command"),
            result = &mut fold => panic!("usage fold returned before parent command: {result}"),
        };
    let SessionCommand::RecordSubagentUsage { respond_to, .. } = command else {
        panic!("expected RecordSubagentUsage");
    };
    assert!(
            tokio::time::timeout(std::time::Duration::ZERO, &mut fold)
                .await
                .is_err(),
            "child return must wait for usage acknowledgement"
        );
    assert!(parent_cmd_rx.try_recv().is_err());
    respond_to.send(()).expect("usage ack");
    assert!(fold.await);
    let (gateway, _gateway_rx) = test_gateway_with_receiver();
    let mut request = auto_wake_test_request("usage-order");
    request.run_in_background = false;
    let mut completion_data = ShellCompletionData::from_context(&ctx);
    completion_data.spawned_notification_emitted = true;
    let completion = ChildCompletion {
        request,
        result: SubagentResult {
            success: true,
            subagent_id: "usage-order".to_string(),
            child_session_id: "usage-order".to_string(),
            ..Default::default()
        },
        completion_data,
        disposition: CompletionDisposition {
            foreground_delivered: true,
            backgrounded: false,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: false,
        },
    };
    let will_wake = will_wake_for(&completion);
    present_child_completion(completion, &gateway, will_wake);
    assert!(matches!(
            parent_cmd_rx.try_recv(),
            Ok(SessionCommand::FuigoSessionNotification {
                notification: SessionNotification {
                    update: SessionUpdate::SubagentFinished { .. },
                    ..
                }
            })
        ));
}
/// Regression: reads of the child session's own actors (chat state,
/// signals) must not park teardown when the child thread is synchronously
/// blocked — the actors share its current-thread runtime — and must
/// degrade to the cheap fallback in bounded time.
#[tokio::test(start_paused = true)]
async fn child_actor_query_is_bounded_when_the_actor_never_answers() {
    let tokens = tokio::time::timeout(
            20 * CHILD_ACTOR_ACK_TIMEOUT,
            child_actor_query("test_query", std::future::pending::<u64>(), 7),
        )
        .await
        .expect("child-actor queries must complete in bounded time");
    assert_eq!(tokens, 7, "a starved query must degrade to the fallback");
}
/// Regression: a wedged child actor that never answers `TakeTurnMessages`
/// must not park teardown ahead of the bounded upload set, and the
/// timed-out take must surface as the recorded miss, not an empty turn.
#[tokio::test(start_paused = true)]
async fn turn_message_take_is_bounded_and_records_the_wedge() {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let taken = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            take_child_turn_messages(&cmd_tx, deadline),
        )
        .await
        .expect("the take must be bounded under a wedged child actor");
    assert!(matches!(
            taken,
            crate::upload::turn::TurnMessages::Missing(
                crate::upload::turn::MissingTurnMessages::TakeTimedOut
            )
        ));
}
/// The dead-actor takes — command channel closed, or responder dropped
/// without an answer — are recorded misses, not genuinely empty turns.
#[tokio::test(start_paused = true)]
async fn turn_message_take_records_the_miss_when_the_actor_is_gone() {
    use crate::upload::turn::{MissingTurnMessages, TurnMessages};
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let (closed_tx, closed_rx) = mpsc::unbounded_channel();
    drop(closed_rx);
    let taken = take_child_turn_messages(&closed_tx, deadline).await;
    assert!(
            matches!(
                taken,
                TurnMessages::Missing(MissingTurnMessages::ChannelDropped)
            ),
            "a closed command channel must not pass for an empty turn"
        );
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    let actor = tokio::spawn(async move {
        match cmd_rx.recv().await {
            Some(SessionCommand::TakeTurnMessages { respond_to }) => drop(respond_to),
            _ => panic!("expected TakeTurnMessages"),
        }
    });
    let taken = take_child_turn_messages(&cmd_tx, deadline).await;
    actor.await.expect("actor task");
    assert!(
            matches!(
                taken,
                TurnMessages::Missing(MissingTurnMessages::ChannelDropped)
            ),
            "a dropped responder must not pass for an empty turn"
        );
}
/// A real `SessionHandle` whose child-session actors never answer: the
/// command channel is held open but unserviced and the signals actor is
/// never run — the shape a tool synchronously blocking the child session
/// thread leaves behind. The receiver and actor must stay alive so sends
/// succeed but never get answered.
fn wedged_child_handle() -> (
    SessionHandle,
    mpsc::UnboundedReceiver<SessionCommand>,
    crate::session::signals::SessionSignalsActor,
) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (persistence_tx, _persistence_rx) = mpsc::unbounded_channel();
    let (hunk_event_tx, _hunk_event_rx) = mpsc::unbounded_channel();
    let hunk_tracker_handle = fuigo_hunk_tracker::HunkTrackerActor::spawn(
        "test".to_string(),
        PathBuf::from("/tmp"),
        hunk_event_tx,
        fuigo_hunk_tracker::TrackingMode::AllDirty,
        CancellationToken::new(),
    );
    let (signals_handle, signals_actor) = crate::session::signals::SessionSignalsActor::new();
    let handle = SessionHandle {
        cmd_tx,
        peer_gate: Default::default(),
        persistence_tx,
        current_prompt_id: std::sync::Arc::new(std::sync::Mutex::new(None)),
        pending_interactions: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
        info: SessionInfo {
            id: acp::SessionId::new("test"),
            cwd: "/tmp".to_string(),
        },
        max_turns: None,
        resolved_tool_overrides: std::sync::Arc::new(arc_swap::ArcSwapOption::empty()),
        hunk_tracker_handle,
        chat_state_handle: fuigo_chat_state::ChatStateHandle::noop(),
        signals_handle,
        gateway_enabled: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        status_line_enabled: std::sync::Arc::new(
            std::sync::atomic::AtomicBool::new(false),
        ),
        client_caps: crate::session::notifications::SessionClientCaps::new(false, true),
        mcp_servers: Default::default(),
        initial_client_mcp_servers: Default::default(),
        display_cwd: None,
        feedback_manager: std::sync::Arc::new(
            crate::session::feedback_manager::FeedbackManager::local_only("test"),
        ),
        upload_queue: std::sync::Arc::new(std::sync::OnceLock::new()),
        upload_failures_since_success: std::sync::Arc::new(
            std::sync::atomic::AtomicU64::new(0),
        ),
        tool_context: crate::tools::ToolContext::new_local_context(
            fuigo_paths::AbsPathBuf::new(crate::test_support::abs_tmp()).unwrap(),
            std::sync::Arc::new(
                fuigo_workspace::file_system::LocalFs::new(PathBuf::from("/tmp")),
            ),
            std::sync::Arc::new(crate::terminal::LocalTerminalRunner),
        ),
        model_id: acp::ModelId::new("test-model"),
        spawn_snapshot: crate::session::SpawnSnapshot {
            applied_tool_overrides: None,
        },
        scheduler_background_loops: true,
        reasoning_effort: None,
        context_window_selection: Default::default(),
        yolo_mode: false,
        origin_client: None,
        code_nav_enabled: false,
        ask_user_question_enabled: true,
        non_interactive: false,
        plan_mode: std::sync::Arc::new(
            parking_lot::Mutex::new(
                crate::session::plan_mode::PlanModeTracker::new(PathBuf::from("/tmp")),
            ),
        ),
        current_prompt_mode: std::sync::Arc::new(parking_lot::Mutex::new(
            crate::session::plan_mode::PromptMode::Agent,
        )),
        force_compact: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        permission_handle: fuigo_workspace::permission::PermissionHandle::allow_all(),
        attribution_callback: None,
        agent_name: "fuigo-build".to_string(),
        agent_tools: Default::default(),
        managed_mcp_proxy_base_url: String::new(),
        session_default_agent_profile: None,
        restricted_profile: false,
        allowed_subagent_types: None,
        hook_registry: Default::default(),
        plugin_registry: Default::default(),
        workspace_ops: fuigo_workspace::WorkspaceOps::for_test(),
        terminal_backend: None,
        tools_notification_handle: None,
        scheduler_handle: Default::default(),
    };
    (handle, cmd_rx, signals_actor)
}
/// Regression: a cancel that cannot read the child's signals (wedged
/// actor) must fail closed — "no answer" is not "no work done" — so the
/// usage fold marks the parent's bill incomplete instead of folding a
/// clean ledger over the cancelled turn's in-flight sampling.
#[tokio::test(start_paused = true)]
async fn cancelled_attempt_fails_closed_when_the_signals_read_never_answers() {
    let (child_handle, _cmd_rx, _signals_actor) = wedged_child_handle();
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();
    let request = auto_wake_test_request("cancel-wedge");
    let outcome = tokio::time::timeout(
            20 * CHILD_ACTOR_ACK_TIMEOUT,
            run_one_turn_attempt(OneTurnAttemptInput {
                child_handle: &child_handle,
                request: &request,
                worktree_path: None,
                task_prompt_text: "task",
                inherited_tool_overrides: None,
                gcs_bucket_url: None,
                gcs_upload_method: None,
                cancel_token,
                child_run_started_at: std::time::Instant::now(),
                prompt_admitted: tokio::sync::oneshot::channel().0,
            }),
        )
        .await
        .expect(
            "a cancelled attempt must complete in bounded time under a wedged child",
        );
    assert!(outcome.result.cancelled);
    assert!(
            outcome.cancellation_may_hide_usage,
            "an unanswered signals read must not pass for 'no work done'"
        );
}
/// The child's initial task prompt is text the parent MODEL wrote: it must carry the explicit `SubagentTask` origin
/// (never `None`, which the child session would treat as a typed user prompt).
#[tokio::test(start_paused = true)]
async fn task_prompt_is_sent_with_the_subagent_task_origin() {
    let (child_handle, mut cmd_rx, _signals_actor) = wedged_child_handle();
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();
    let request = auto_wake_test_request("task-origin");
    let _ = tokio::time::timeout(
        20 * CHILD_ACTOR_ACK_TIMEOUT,
        run_one_turn_attempt(OneTurnAttemptInput {
            child_handle: &child_handle,
            request: &request,
            worktree_path: None,
            task_prompt_text: "/always-approve",
            inherited_tool_overrides: None,
            gcs_bucket_url: None,
            gcs_upload_method: None,
            cancel_token,
            child_run_started_at: std::time::Instant::now(),
            prompt_admitted: tokio::sync::oneshot::channel().0,
        }),
    )
    .await;
    let mut seen = false;
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let SessionCommand::Prompt { origin, verbatim, prompt_blocks, .. } = cmd {
            assert_eq!(origin, crate::session::PromptOrigin::SubagentTask);
            assert!(verbatim, "truncation rules via `verbatim` are unchanged");
            assert_eq!(prompt_blocks.len(), 1);
            seen = true;
        }
    }
    assert!(seen, "the task prompt command was sent");
}
/// Design A7 (Murage P15): a subagent's turn is an internal turn whose origin is the client prompt captured when the
/// spawn (or wake) was asked for, so every MCP `tools/call` the child makes carries `originPromptId` = that prompt (its
/// `promptId` is the child's own). Returns what `prompt_scope_for_turn` reads when the child turn starts.
async fn a7_recorded_origin(
    child_id: &str,
    parent_session_id: &str,
    parent_prompt_id: Option<&str>,
    origin_prompt_id: Option<&str>,
) -> Option<Option<String>> {
    use crate::session::prompt_scope as ps;
    let child = std::sync::Arc::new(ps::PromptScopeRegistry::default());
    ps::register_session(child_id, &child);
    let (child_handle, mut cmd_rx, _signals_actor) = wedged_child_handle();
    let cancel_token = CancellationToken::new();
    cancel_token.cancel();
    let mut request = auto_wake_test_request(child_id);
    request.parent_session_id = parent_session_id.into();
    request.parent_prompt_id = parent_prompt_id.map(Into::into);
    request.runtime_overrides.origin_prompt_id = origin_prompt_id.map(Into::into);
    let _ = tokio::time::timeout(
        20 * CHILD_ACTOR_ACK_TIMEOUT,
        run_one_turn_attempt(OneTurnAttemptInput {
            child_handle: &child_handle,
            request: &request,
            worktree_path: None,
            task_prompt_text: "task",
            inherited_tool_overrides: None,
            gcs_bucket_url: None,
            gcs_upload_method: None,
            cancel_token,
            child_run_started_at: std::time::Instant::now(),
            prompt_admitted: tokio::sync::oneshot::channel().0,
        }),
    )
    .await;
    let mut child_prompt_id = None;
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let SessionCommand::Prompt { prompt_id, .. } = cmd {
            child_prompt_id = Some(prompt_id);
        }
    }
    child.take_internal_origin(&child_prompt_id.expect("the task prompt command was sent"))
}

#[tokio::test(start_paused = true)]
async fn a_subagent_turn_is_rooted_in_the_client_prompt_captured_at_spawn() {
    use crate::session::prompt_scope::{self as ps, PromptScope};
    // The root session runs client prompt `a7-root`; its child runs internal turn `a7-mid`.
    let root = std::sync::Arc::new(ps::PromptScopeRegistry::default());
    ps::register_session("a7-root-session", &root);
    root.begin_turn(&PromptScope::client("a7-root"));
    // A grandchild spawned from `a7-mid` is reparented to the root session, which never ran `a7-mid`: only the origin
    // captured at spawn names the root.
    assert_eq!(
        a7_recorded_origin("a7-grandchild", "a7-root-session", Some("a7-mid"), Some("a7-root")).await,
        Some(Some("a7-root".to_string())),
        "a nested child names the ROOT client prompt"
    );
    // A woken child: the wake clears `parent_prompt_id` and carries the waking prompt.
    assert_eq!(
        a7_recorded_origin("a7-woken", "a7-root-session", None, Some("a7-p2")).await,
        Some(Some("a7-p2".to_string())),
        "a woken child names the prompt that woke it"
    );
    // A harness spawn that carries none falls back to its parent turn's root.
    assert_eq!(
        a7_recorded_origin("a7-harness", "a7-root-session", Some("a7-root"), None).await,
        Some(Some("a7-root".to_string())),
    );
    // Outside any prompt: no origin is invented.
    assert_eq!(
        a7_recorded_origin("a7-unrooted", "a7-root-session", None, None).await,
        Some(None),
    );
}
/// Regression: a wedged child actor must not park teardown on the
/// streaming-capture take; the capture is skipped in bounded time.
#[tokio::test(start_paused = true)]
async fn streaming_partial_take_is_bounded_when_the_child_actor_is_wedged() {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let capture = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            take_child_streaming_partial(
                &cmd_tx,
                deadline,
                "prompt-1".into(),
                false,
                None,
            ),
        )
        .await
        .expect("the streaming take must be bounded under a wedged child actor");
    assert!(capture.is_none(), "a timed-out take skips the capture");
}
/// Regression: the resolved-model read for turn_result.json must degrade
/// to the configured model id in bounded time under a wedged child actor.
#[tokio::test(start_paused = true)]
async fn resolved_model_read_is_bounded_and_falls_back_to_configured() {
    let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(60);
    let resolved = tokio::time::timeout(
            std::time::Duration::from_secs(3600),
            resolve_child_model(&cmd_tx, deadline, Some("configured-model".into())),
        )
        .await
        .expect("the model read must be bounded under a wedged child actor");
    assert_eq!(resolved.as_deref(), Some("configured-model"));
}
/// Clients that do not ask for cut calls must not see a bill marked incomplete because a report of them was lost.
#[tokio::test]
async fn a_lost_report_of_cut_calls_alone_is_not_a_miss() {
    let mut child = fuigo_chat_state::UsageLedger::default();
    child.record_cut_call("m", None);
    let rows: Vec<_> = child.by_model.clone().into_iter().collect();
    assert!(record_subagent_usage(None, Some(rows.clone()), None, false).await);
    assert!(!record_subagent_usage(None, Some(rows), None, true).await);
    child.record_main_loop_call("m", &Default::default(), None, None);
    let rows: Vec<_> = child.by_model.into_iter().collect();
    assert!(!record_subagent_usage(None, Some(rows), None, false).await);
}
/// Regression: a completed child's usage fold must not park forever behind
/// a parent actor that never services `cmd_rx`; that leaked the child's
/// session thread, fs watchers, and fds.
#[tokio::test(start_paused = true)]
async fn usage_fold_is_bounded_when_parent_never_services_commands() {
    let (parent_cmd_tx, _parent_cmd_rx) = mpsc::unbounded_channel();
    let by_model = vec![(
            "test-model".to_string(),
            fuigo_chat_state::UsageTotals {
                input_tokens: 10,
                ..Default::default()
            },
        )];
    let folded = tokio::time::timeout(
            20 * PARENT_ACK_TIMEOUT,
            record_subagent_usage(
                Some(&parent_cmd_tx),
                Some(by_model),
                Some("parent-prompt".to_string()),
                false,
            ),
        )
        .await
        .expect("usage fold must complete in bounded time under a starved parent");
    assert!(
            !folded,
            "an unacked fold must report a miss so the sticky fallback marks the bill incomplete"
        );
}
/// Regression: when the parent never acks, the usage-not-applied mark must
/// fall through to the coordinator's report-level sticky in bounded time.
#[tokio::test(start_paused = true)]
async fn usage_not_applied_mark_falls_back_to_coordinator_when_parent_is_starved() {
    let (parent_cmd_tx, _parent_cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mark = mark_child_usage_not_applied_with_fallback(
        Some(&parent_cmd_tx),
        &event_tx,
        "parent-sess",
        Some("prompt-1".to_string()),
    );
    let coordinator = async {
        let event = event_rx.recv().await.expect("coordinator fallback event");
        let SubagentEvent::MarkUsageNotApplied(req) = event else {
            panic!("expected MarkUsageNotApplied");
        };
        assert_eq!(req.parent_session_id, "parent-sess");
        assert_eq!(req.prompt_id, "prompt-1");
        let _ = req.respond_to.send(());
    };
    tokio::time::timeout(
            20 * PARENT_ACK_TIMEOUT,
            async { tokio::join!(mark, coordinator) },
        )
        .await
        .expect(
            "usage-not-applied mark must complete in bounded time under a starved parent",
        );
}
/// A parent that acks the mark in time owns it: the coordinator fallback
/// must not fire (a double mark would double-report the sticky).
#[tokio::test]
async fn usage_not_applied_mark_skips_coordinator_when_parent_acks() {
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mark = mark_child_usage_not_applied_with_fallback(
        Some(&parent_cmd_tx),
        &event_tx,
        "parent-sess",
        Some("prompt-1".to_string()),
    );
    let parent = async {
        match parent_cmd_rx.recv().await.expect("parent mark command") {
            SessionCommand::MarkSubagentUsageNotApplied { respond_to, .. } => {
                let _ = respond_to.send(());
            }
            _ => panic!("expected MarkSubagentUsageNotApplied"),
        }
    };
    tokio::join!(mark, parent);
    assert!(
            event_rx.try_recv().is_err(),
            "a parent-acked mark must not also mark the coordinator sticky"
        );
}
/// With no parent command channel the mark goes straight to the
/// coordinator's report-level sticky.
#[tokio::test]
async fn usage_not_applied_mark_goes_straight_to_coordinator_without_parent() {
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mark = mark_child_usage_not_applied_with_fallback(
        None,
        &event_tx,
        "parent-sess",
        Some("prompt-1".to_string()),
    );
    let coordinator = async {
        let event = event_rx.recv().await.expect("coordinator fallback event");
        let SubagentEvent::MarkUsageNotApplied(req) = event else {
            panic!("expected MarkUsageNotApplied");
        };
        assert_eq!(req.parent_session_id, "parent-sess");
        assert_eq!(req.prompt_id, "prompt-1");
        let _ = req.respond_to.send(());
    };
    tokio::join!(mark, coordinator);
}
/// Terminal backend whose actor never answers — models a parent terminal
/// actor starved by a busy turn.
struct StarvedTerminal;
#[async_trait::async_trait]
impl fuigo_tools::computer::types::TerminalBackend for StarvedTerminal {
    async fn run(
        &self,
        _request: fuigo_tools::computer::types::TerminalRunRequest,
    ) -> Result<
        fuigo_tools::computer::types::TerminalRunResult,
        fuigo_tools::computer::types::ComputerError,
    > {
        std::future::pending().await
    }
    async fn run_background(
        &self,
        _request: fuigo_tools::computer::types::TerminalRunRequest,
    ) -> Result<
        fuigo_tools::computer::types::BackgroundHandle,
        fuigo_tools::computer::types::ComputerError,
    > {
        std::future::pending().await
    }
    async fn get_task(
        &self,
        _task_id: &str,
    ) -> Option<fuigo_tools::computer::types::TaskSnapshot> {
        std::future::pending().await
    }
    async fn kill_task(
        &self,
        _task_id: &str,
    ) -> fuigo_tools::computer::types::KillOutcome {
        std::future::pending().await
    }
    async fn wait_for_completion(
        &self,
        _task_id: &str,
        _timeout: Option<std::time::Duration>,
    ) -> Option<fuigo_tools::computer::types::TaskSnapshot> {
        std::future::pending().await
    }
    async fn list_tasks(&self) -> Vec<fuigo_tools::computer::types::TaskSnapshot> {
        std::future::pending().await
    }
    async fn reparent_notifications(
        &self,
        _old_owner_session_id: &str,
        _new_owner_session_id: &str,
        _new_handle: fuigo_tools::notification::types::ToolNotificationHandle,
        _backend_weak: std::sync::Weak<
            dyn fuigo_tools::computer::types::TerminalBackend,
        >,
    ) {
        std::future::pending().await
    }
}
/// Regression: the goal-task snapshot and the notification reparent must
/// not park a completed child before Shutdown when the parent terminal
/// actor never answers; a timed-out snapshot skips goal-turn tagging
/// instead of sending a partial record.
#[tokio::test(start_paused = true)]
async fn reparent_is_bounded_when_terminal_actor_never_answers() {
    let parent_tb: std::sync::Arc<
        dyn fuigo_tools::computer::types::TerminalBackend,
    > = std::sync::Arc::new(StarvedTerminal);
    let notif_handle = fuigo_tools::notification::types::ToolNotificationHandle::noop();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    tokio::time::timeout(
            20 * PARENT_ACK_TIMEOUT,
            reparent_surviving_child_tasks(
                &parent_tb,
                &notif_handle,
                Some(&cmd_tx),
                "child-sess",
                "parent-sess",
                false,
            ),
        )
        .await
        .expect("teardown must reach Shutdown under a starved terminal actor");
    assert!(
            cmd_rx.try_recv().is_err(),
            "a timed-out list_tasks must not record goal-turn task ids"
        );
}
/// Invariant: resolving a subagent applies the parent session's
/// `--tools`/`--disallowed-tools`/`--permission-mode` — driven through
/// `resolve_agent_definition` so the spawn path can't skip them.
/// Invariant: resolving a subagent applies the parent session's `--tools`/`--disallowed-tools`/`--permission-mode`.
/// They flow through `resolve_agent_definition` so the spawn path can't skip them.
#[tokio::test]
async fn subagent_inherits_session_cli_overrides() {
    use fuigo_agent::config::{AgentDefinition, PermissionMode};
    let mut probe = AgentDefinition::general_purpose();
    probe.name = "session-override-probe".into();
    probe.permission_mode = PermissionMode::Plan;
    probe.disallowed_tools = vec!["write".into()];
    let mut config = crate::agent::config::Config::default();
    config.cli_agents = vec![probe];
    config.cli_agent_overrides = crate::agent::config::CliAgentOverrides {
        tools: Some(vec!["read_file".into(), "grep".into()]),
        disallowed_tools: Some(vec!["web_search".into(), "write".into()]),
        permission_mode: Some(PermissionMode::AcceptEdits),
        ..Default::default()
    };
    let mut ctx = ctx_with_toggle(std::collections::HashMap::new());
    ctx.agent_config = Some(config);
    let def = resolve_agent_definition("session-override-probe", &ctx)
        .expect("cli agent resolves");
    assert_eq!(
            def.session_tools_allowlist.as_deref(),
            Some(&["read_file".into(), "grep".into()][..])
        );
    assert_eq!(
            def.session_tools_denylist.as_deref(),
            Some(&["web_search".into(), "write".into()][..])
        );
    assert_eq!(def.disallowed_tools, vec!["write"]);
    assert_eq!(def.permission_mode, PermissionMode::AcceptEdits);
}
#[test]
fn subagent_bypass_permission_mode_gated_by_policy_pin() {
    use fuigo_agent::config::PermissionMode;
    const PIN: &str = fuigo_workspace::permission::resolution::YOLO_PIN_REASON_REQUIREMENTS;
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::BypassPermissions, false, None),
            PermissionMode::BypassPermissions,
        );
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::BypassPermissions, false, Some(PIN)),
            PermissionMode::Default,
        );
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::Plan, false, Some(PIN)),
            PermissionMode::Plan,
        );
    assert_eq!(
            resolve_subagent_permission_mode(PermissionMode::BypassPermissions, true, None),
            PermissionMode::Default,
        );
}
/// A bypass child under an asking parent produces a notice; nothing else does.
#[test]
fn subagent_bypass_under_asking_parent_produces_a_notice() {
    use fuigo_agent::config::PermissionMode;
    let note = subagent_bypass_notice("reviewer", &PermissionMode::BypassPermissions, false)
        .expect("a bypass child of an asking parent must be announced");
    assert!(note.contains("reviewer") && note.contains("bypassPermissions"), "{note}");
    assert_eq!(
        subagent_bypass_notice("reviewer", &PermissionMode::BypassPermissions, true),
        None,
        "a parent that already approves everything needs no notice"
    );
    assert_eq!(subagent_bypass_notice("reviewer", &PermissionMode::Default, false), None);
    assert_eq!(subagent_bypass_notice("reviewer", &PermissionMode::AcceptEdits, false), None);
}
/// The subagent emitter's persist hop (`SessionCommand`) and live broadcast must carry the SAME `eventId`, minted before the fork.
/// Divergent or missing ids degrade cursor reconnects to full replays or re-applied lines.
#[tokio::test]
async fn emit_subagent_notification_stamps_one_event_id_on_both_paths() {
    use crate::test_support::lsp_runtime::test_gateway_with_receiver;
    let (gateway, mut gateway_rx) = test_gateway_with_receiver();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
    emit_subagent_notification(
        &gateway,
        "parent-sess",
        SessionUpdate::SubagentFinished {
            subagent_id: "sa-1".into(),
            child_session_id: "child-1".into(),
            status: "completed".into(),
            error: None,
            tool_calls: 0,
            turns: 0,
            duration_ms: 5,
            tokens_used: 0,
            output: None,
            will_wake: false,
        },
        Some(&cmd_tx),
    );
    let persisted_id = match cmd_rx.try_recv().expect("persist hop must fire") {
        SessionCommand::FuigoSessionNotification { notification } => {
            notification
                .meta
                .as_ref()
                .and_then(|m| m.get("eventId"))
                .and_then(|v| v.as_str())
                .expect("persisted subagent lines must carry an eventId")
                .to_string()
        }
        _ => panic!("expected FuigoSessionNotification"),
    };
    assert!(persisted_id.starts_with("parent-sess-"));
    let broadcast_id = match gateway_rx.try_recv().expect("broadcast must fire") {
        fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
            let params: serde_json::Value = serde_json::from_str(
                    args.request.params.get(),
                )
                .unwrap();
            params["_meta"]["eventId"].as_str().unwrap().to_string()
        }
        _ => panic!("expected ExtNotification"),
    };
    assert_eq!(persisted_id, broadcast_id);
}
#[test]
fn subagent_max_turns_definition_can_tighten_parent_limit() {
    assert_eq!(super::resolve_subagent_max_turns(Some(2), Some(5)), Some(2));
    assert_eq!(super::resolve_subagent_max_turns(Some(100), Some(5)), Some(5));
    assert_eq!(super::resolve_subagent_max_turns(Some(7), None), Some(7));
    assert_eq!(super::resolve_subagent_max_turns(None, Some(5)), Some(5));
}
#[test]
fn resume_worktree_action_covers_three_outcomes() {
    use super::{ResumeWorktreeAction, resume_worktree_action};
    assert_eq!(
            resume_worktree_action(true, Some("refs/fuigo/subagents/x")),
            ResumeWorktreeAction::Rehydrate
        );
    assert_eq!(
            resume_worktree_action(false, Some("refs/fuigo/subagents/x")),
            ResumeWorktreeAction::Rehydrate
        );
    assert_eq!(
            resume_worktree_action(true, None),
            ResumeWorktreeAction::Reuse
        );
    assert_eq!(
            resume_worktree_action(false, None),
            ResumeWorktreeAction::Shared
        );
}
#[test]
fn should_auto_wake_subagent_truth_table() {
    let wakeable = AutoWakeInputs {
        run_in_background: true,
        cancelled: false,
        auto_wake_enabled: true,
        block_waited: false,
        explicitly_killed: false,
        goal_loop_active: false,
        parent_channel_open: true,
    };
    assert!(should_auto_wake_subagent(wakeable));
    let suppressed = [
        AutoWakeInputs {
            run_in_background: false,
            ..wakeable
        },
        AutoWakeInputs {
            cancelled: true,
            ..wakeable
        },
        AutoWakeInputs {
            auto_wake_enabled: false,
            ..wakeable
        },
        AutoWakeInputs {
            block_waited: true,
            ..wakeable
        },
        AutoWakeInputs {
            explicitly_killed: true,
            ..wakeable
        },
        AutoWakeInputs {
            goal_loop_active: true,
            ..wakeable
        },
        AutoWakeInputs {
            parent_channel_open: false,
            ..wakeable
        },
    ];
    for (i, inputs) in suppressed.into_iter().enumerate() {
        assert!(!should_auto_wake_subagent(inputs), "suppressed case {i}");
    }
}
fn auto_wake_test_request(id: &str) -> SubagentRequest {
    SubagentRequest {
        id: id.into(),
        prompt: String::new(),
        description: "explore".into(),
        subagent_type: "general-purpose".into(),
        parent_session_id: "parent".into(),
        parent_prompt_id: None,
        resume_from: None,
        cwd: None,
        runtime_overrides: Default::default(),
        run_in_background: true,
        surface_completion: true,
        await_to_completion: false,
        fork_context: false,
        owner: SubagentOwner::Task,
        cancel_token: CancellationToken::new(),
        tool_call_id: None,
    }
}
/// The commands the parent session gets when a background run of child `id` completes: its finish notice, then its completion prompt.
pub(crate) fn commands_of_completed_run(
    parent_session_id: &str,
    id: &str,
    parent_prompt_id: Option<&str>,
    origin_prompt_id: Option<&str>,
) -> Vec<SessionCommand> {
    let (gateway, _gateway_rx) = test_gateway_with_receiver();
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    let mut request = auto_wake_test_request(id);
    request.parent_session_id = parent_session_id.into();
    request.parent_prompt_id = parent_prompt_id.map(str::to_owned);
    request.runtime_overrides.origin_prompt_id = origin_prompt_id.map(str::to_owned);
    let completion = ChildCompletion {
        request,
        result: SubagentResult {
            success: true,
            subagent_id: id.into(),
            child_session_id: id.into(),
            ..Default::default()
        },
        completion_data: ShellCompletionData {
            parent_cmd_tx: Some(parent_cmd_tx),
            task_output_tool_name: "get_command_or_subagent_output".into(),
            ..Default::default()
        },
        disposition: CompletionDisposition {
            foreground_delivered: false,
            backgrounded: true,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: true,
        },
    };
    present_child_completion(completion, &gateway, true);
    std::iter::from_fn(|| parent_cmd_rx.try_recv().ok()).collect()
}
/// A completion is presented on the worker pool, so a wake can rebind the child first. The finish notice still names
/// the run that finished.
#[test]
fn a_finish_notice_sent_after_a_wake_names_the_run_that_finished() {
    use crate::session::prompt_scope as ps;
    let registry = std::sync::Arc::new(ps::PromptScopeRegistry::default());
    ps::register_session("r177-notice", &registry);
    ps::bind_subagent("r177-notice", Some("p1"), Some("p1"), "sub");
    ps::bind_subagent("r177-notice", None, Some("p2"), "sub");
    let notice_meta = |parent: Option<&str>, origin: &str| {
        commands_of_completed_run("r177-notice", "sub", parent, Some(origin))
            .into_iter()
            .find_map(|c| match c {
                SessionCommand::FuigoSessionNotification { notification } => notification.meta,
                _ => None,
            })
            .expect("a finish notice with _meta")
    };
    let first = notice_meta(Some("p1"), "p1");
    assert_eq!(first[ps::META_ORIGIN_PROMPT_ID], "p1");
    assert_eq!(first[ps::META_PROMPT_ID], "p1");
    let woken = notice_meta(None, "p2");
    assert_eq!(woken[ps::META_ORIGIN_PROMPT_ID], "p2");
    assert!(woken[ps::META_PROMPT_ID].is_null());
}
#[test]
fn completed_followup_wakes_parent_with_exactly_one_prompt() {
    let (gateway, _gateway_rx) = test_gateway_with_receiver();
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    let folded = reduce_prompt_turn_settlement(PromptTurnSettlementInput {
        result: SubagentResult {
            subagent_id: "sa-followup".into(),
            child_session_id: "sa-followup".into(),
            turns: 2,
            ..Default::default()
        },
        disposition: PromptTurnReceiptDisposition::Completed,
        final_receipt: Some(Ok(crate::session::commands::ok_end_turn(1, None))),
        final_text: "follow-up result".to_string(),
        was_cancelled: false,
    });
    assert!(folded.result.success);
    assert!(!folded.result.cancelled);
    let completion = ChildCompletion {
        request: auto_wake_test_request("sa-followup"),
        result: folded.result,
        completion_data: ShellCompletionData {
            auto_wake_enabled: true,
            parent_cmd_tx: Some(parent_cmd_tx),
            task_output_tool_name: "get_command_or_subagent_output".into(),
            spawned_notification_emitted: true,
            ..Default::default()
        },
        disposition: CompletionDisposition {
            foreground_delivered: false,
            backgrounded: true,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: true,
        },
    };
    let will_wake = will_wake_for(&completion);
    assert!(will_wake);
    present_child_completion(completion, &gateway, will_wake);
    let mut finish_count = 0;
    let mut prompt_count = 0;
    while let Ok(command) = parent_cmd_rx.try_recv() {
        match command {
            SessionCommand::FuigoSessionNotification {
                notification: SessionNotification {
                    update: SessionUpdate::SubagentFinished {
                        status,
                        turns,
                        will_wake,
                        ..
                    },
                    ..
                },
            } => {
                assert_eq!((status.as_str(), turns, will_wake), ("completed", 2, true));
                finish_count += 1;
            }
            SessionCommand::Prompt { prompt_id, .. } => {
                assert!(prompt_id.starts_with("subagent-completed-"));
                prompt_count += 1;
            }
            _ => panic!("unexpected parent command"),
        }
    }
    assert_eq!((finish_count, prompt_count), (1, 1));
}
#[test]
fn inject_subagent_completed_prompt_sends_prompt_and_marks_delivered() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let reservations = fuigo_tools::reminders::task_completion::TaskCompletionReservations::default();
    let mut request = auto_wake_test_request("sa-1");
    request.runtime_overrides.loop_task_id = Some("loop-123".into());
    let result = SubagentResult {
        success: true,
        subagent_id: "sa-1".into(),
        child_session_id: "sa-1".into(),
        ..Default::default()
    };
    reservations.reserve("sa-1".into());
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-1",
        result: &result,
        request: &request,
        task_completion_reservations: &Some(reservations.clone()),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: Some("renamed_scheduler_delete"),
        scheduler_create_tool_name: Some("renamed_scheduler_create"),
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    match cmd_rx.try_recv().expect("expected synthetic Prompt") {
        SessionCommand::Prompt { prompt_id, prompt_blocks, verbatim, .. } => {
            assert!(prompt_id.starts_with("subagent-completed-"));
            assert!(verbatim);
            let prompt = prompt_blocks
                .iter()
                .filter_map(|block| match block {
                    acp::ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<String>();
            assert!(prompt.contains(
                "Check the subagent output using get_command_or_subagent_output(\"sa-1\")"
            ));
            assert!(prompt.contains("renamed_scheduler_delete(\"loop-123\")"));
            assert!(prompt.contains(
                "renamed_scheduler_create(new_prompt, interval, \"loop-123\")"
            ));
            assert!(!prompt.contains("update it with scheduler_create("));
        }
        _ => panic!("expected SessionCommand::Prompt"),
    }
    assert_eq!(reservations.snapshot(), vec!["sa-1".to_string()]);
}
#[test]
fn inject_subagent_completed_prompt_omits_cleanup_without_loop_task() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let request = auto_wake_test_request("sa-no-loop");
    let result = SubagentResult {
        success: true,
        subagent_id: "sa-no-loop".into(),
        child_session_id: "sa-no-loop".into(),
        ..Default::default()
    };
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-no-loop",
        result: &result,
        request: &request,
        task_completion_reservations: &None,
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: Some("scheduler_delete"),
        scheduler_create_tool_name: Some("scheduler_create"),
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    let SessionCommand::Prompt { prompt_blocks, .. } = cmd_rx
        .try_recv()
        .expect("expected synthetic Prompt") else {
        panic!("expected SessionCommand::Prompt");
    };
    let prompt = prompt_blocks
        .iter()
        .filter_map(|block| match block {
            acp::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(!prompt.contains("scheduler_delete"));
    assert!(!prompt.contains("no longer relevant"));
    assert!(!prompt.contains("Check the subagent output"));
}
#[test]
fn inject_subagent_completed_prompt_bails_when_goal_loop_activates_in_gap() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let reservations = fuigo_tools::reminders::task_completion::TaskCompletionReservations::default();
    reservations.reserve("sa-goal".into());
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-goal",
        result: &SubagentResult {
            success: true,
            subagent_id: "sa-goal".into(),
            child_session_id: "sa-goal".into(),
            ..Default::default()
        },
        request: &auto_wake_test_request("sa-goal"),
        task_completion_reservations: &Some(reservations.clone()),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: None,
        scheduler_create_tool_name: None,
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(true),
    });
    assert!(cmd_rx.try_recv().is_err(), "no prompt when the goal loop owns the cadence");
    assert!(!reservations.contains("sa-goal"), "this attempt's reservation must be released");
}
#[test]
fn inject_subagent_completed_prompt_releases_reservation_when_parent_closed() {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    drop(cmd_rx);
    let reservations = fuigo_tools::reminders::task_completion::TaskCompletionReservations::default();
    reservations.reserve("sa-closed".into());
    reservations.reserve("sa-closed".into());
    let (trace_tx, mut trace_rx) = mpsc::unbounded_channel();
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-closed",
        result: &SubagentResult {
            success: true,
            subagent_id: "sa-closed".into(),
            child_session_id: "sa-closed".into(),
            ..Default::default()
        },
        request: &auto_wake_test_request("sa-closed"),
        task_completion_reservations: &Some(reservations.clone()),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: None,
        scheduler_create_tool_name: None,
        synthetic_trace_tx: &Some(trace_tx),
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    assert!(
            reservations.contains("sa-closed"),
            "send failure must release only the reservation acquired by this attempt"
        );
    reservations.release("sa-closed");
    assert!(!reservations.contains("sa-closed"));
    assert!(trace_rx.try_recv().is_err());
}
#[test]
fn persist_gate_only_persists_successful_nonempty_outputs() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ok = SubagentResult {
        success: true,
        output: std::sync::Arc::from("text"),
        ..Default::default()
    };
    assert_eq!(
            persist_subagent_output(&SubagentRecords::fixture(dir.path()), &ok),
            Some(dir.path().to_path_buf())
        );
    let empty = SubagentResult {
        success: true,
        ..Default::default()
    };
    assert_eq!(persist_subagent_output(&SubagentRecords::fixture(dir.path()), &empty), None);
    let failed = SubagentResult {
        success: false,
        output: std::sync::Arc::from("partial"),
        ..Default::default()
    };
    assert_eq!(persist_subagent_output(&SubagentRecords::fixture(dir.path()), &failed), None);
}
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[test]
fn subagent_output_roundtrips_through_output_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    let output = "line one\nline two with unicode ✓";
    assert!(write_subagent_output(&SubagentRecords::fixture(dir.path()), output));
    assert_eq!(read_subagent_output(dir.path()).as_deref(), Some(output));
    assert_eq!(read_subagent_output(&dir.path().join("missing")), None);
    std::fs::write(dir.path().join("output.json"), "not json").expect("corrupt file");
    assert_eq!(read_subagent_output(dir.path()), None);
}
#[test]
fn partial_override_fills_from_role() {
    let overrides = SubagentRuntimeOverrides {
        model: Some("explicit-model".into()),
        ..Default::default()
    };
    let role = fuigo_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        default_capability_mode: Some("execute".into()),
        ..Default::default()
    };
    let resolved = resolve_effective_overrides(
        &overrides,
        Some(&role),
        &HashMap::new(),
        None,
        None,
    );
    assert_eq!(resolved.model.as_deref(), Some("explicit-model"));
    assert_eq!(
            resolved.capability_mode,
            Some(fuigo_tool_types::SubagentCapabilityMode::Execute)
        );
}
#[test]
fn invalid_role_capability_mode_ignored() {
    let overrides = SubagentRuntimeOverrides::default();
    let role = fuigo_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        default_capability_mode: Some("invalid-mode".into()),
        ..Default::default()
    };
    let resolved = resolve_effective_overrides(
        &overrides,
        Some(&role),
        &HashMap::new(),
        None,
        None,
    );
    assert!(
            resolved.capability_mode.is_none(),
            "invalid role mode should not produce a capability_mode"
        );
}
#[test]
fn persona_resolved_from_config() {
    let overrides = SubagentRuntimeOverrides {
        persona: Some("researcher".into()),
        ..Default::default()
    };
    let mut personas = HashMap::new();
    personas
        .insert(
            "researcher".to_string(),
            fuigo_subagent_resolution::config::SubagentPersona {
                instructions: Some("Be thorough.".into()),
                ..Default::default()
            },
        );
    let resolved = resolve_effective_overrides(&overrides, None, &personas, None, None);
    assert_eq!(resolved.persona.as_deref(), Some("researcher"));
    assert_eq!(
            resolved.persona_instructions.as_deref(),
            Some("Be thorough.")
        );
}
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[test]
fn persona_inline_plus_file_merged_in_order() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("extra.md"), "File-based content.").unwrap();
    let overrides = SubagentRuntimeOverrides {
        persona: Some("combo".into()),
        ..Default::default()
    };
    let mut personas = HashMap::new();
    personas
        .insert(
            "combo".to_string(),
            fuigo_subagent_resolution::config::SubagentPersona {
                instructions: Some("Inline first.".into()),
                instructions_file: Some("extra.md".into()),
                ..Default::default()
            },
        );
    let resolved = resolve_effective_overrides(
        &overrides,
        None,
        &personas,
        Some(tmp.path()),
        None,
    );
    let pi = resolved.persona_instructions.as_deref().unwrap();
    assert!(
            pi.starts_with("Inline first."),
            "inline should come first: {pi}"
        );
    assert!(
            pi.contains("File-based content."),
            "file content should be included: {pi}"
        );
}
#[test]
fn model_precedence_explicit_over_role_over_persona() {
    let mut personas = HashMap::new();
    personas
        .insert(
            "dev".to_string(),
            fuigo_subagent_resolution::config::SubagentPersona {
                model: Some("persona-model".into()),
                ..Default::default()
            },
        );
    let role = fuigo_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        model: Some("role-model".into()),
        ..Default::default()
    };
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        model: Some("explicit-model".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.model.as_deref(), Some("explicit-model"));
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.model.as_deref(), Some("role-model"));
    let role_no_model = fuigo_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        ..Default::default()
    };
    let r = resolve_effective_overrides(
        &overrides,
        Some(&role_no_model),
        &personas,
        None,
        None,
    );
    assert_eq!(r.model.as_deref(), Some("persona-model"));
    let overrides = SubagentRuntimeOverrides::default();
    let r = resolve_effective_overrides(&overrides, None, &HashMap::new(), None, None);
    assert!(r.model.is_none());
}
#[test]
fn reasoning_effort_precedence_explicit_over_role_over_persona() {
    let mut personas = HashMap::new();
    personas
        .insert(
            "dev".to_string(),
            fuigo_subagent_resolution::config::SubagentPersona {
                reasoning_effort: Some("low".into()),
                ..Default::default()
            },
        );
    let role = fuigo_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        reasoning_effort: Some("medium".into()),
        ..Default::default()
    };
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        reasoning_effort: Some("high".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
    let overrides = SubagentRuntimeOverrides {
        persona: Some("dev".into()),
        ..Default::default()
    };
    let r = resolve_effective_overrides(&overrides, Some(&role), &personas, None, None);
    assert_eq!(r.reasoning_effort.as_deref(), Some("medium"));
    let role_no_re = fuigo_subagent_resolution::config::SubagentRole {
        description: "test".into(),
        ..Default::default()
    };
    let r = resolve_effective_overrides(
        &overrides,
        Some(&role_no_re),
        &personas,
        None,
        None,
    );
    assert_eq!(r.reasoning_effort.as_deref(), Some("low"));
    let overrides = SubagentRuntimeOverrides::default();
    let r = resolve_effective_overrides(&overrides, None, &HashMap::new(), None, None);
    assert!(r.reasoning_effort.is_none());
}
#[test]
fn persona_not_found_produces_error() {
    let overrides = SubagentRuntimeOverrides {
        persona: Some("missing".into()),
        ..Default::default()
    };
    let resolved = resolve_effective_overrides(
        &overrides,
        None,
        &HashMap::new(),
        None,
        None,
    );
    assert!(resolved.persona_error.is_some());
    assert!(
            resolved
                .persona_error
                .as_deref()
                .unwrap()
                .contains("not found"),
        );
}
#[test]
fn prompt_assembly_ordering() {
    let role_prompt = Some(
        "<role-instructions>\nRole content\n</role-instructions>".to_string(),
    );
    let persona_instructions = Some(
        "<persona>\nPersona content\n</persona>".to_string(),
    );
    let task = "Do the task";
    let mut sections = Vec::new();
    sections.push("<fork-context>...</fork-context>".to_string());
    if let Some(ref rp) = role_prompt {
        sections.push(rp.clone());
    }
    if let Some(ref pi) = persona_instructions {
        sections.push(pi.clone());
    }
    sections.push(task.to_string());
    let assembled = sections.join("\n\n");
    let fork_pos = assembled.find("<fork-context>").unwrap();
    let role_pos = assembled.find("<role-instructions>").unwrap();
    let persona_pos = assembled.find("<persona>").unwrap();
    let task_pos = assembled.find("Do the task").unwrap();
    assert!(fork_pos < role_pos, "fork before role");
    assert!(role_pos < persona_pos, "role before persona");
    assert!(persona_pos < task_pos, "persona before task");
}
#[test]
fn no_persona_produces_none() {
    let overrides = SubagentRuntimeOverrides::default();
    let resolved = resolve_effective_overrides(
        &overrides,
        None,
        &HashMap::new(),
        None,
        None,
    );
    assert!(resolved.persona.is_none());
    assert!(resolved.persona_instructions.is_none());
}
#[test]
fn forked_initial_context_normalizes_parent_history() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("UNIQUE_FORK_MARKER_abc123 implement multi-repo fix"),
            ConversationItem::assistant("noted"),
        ];
    let ctx = forked_initial_context(items);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(ctx.copy_error.is_none());
    assert_eq!(ctx.prefix_len, Some(2));
    assert_eq!(ctx.conversation.len(), 2);
    if let ConversationItem::User(ref u) = ctx.conversation[1] {
        let text: String = u
            .content
            .iter()
            .filter_map(|p| match p {
                fuigo_sampling_types::conversation::ContentPart::Text { text } => {
                    Some(text.as_ref())
                }
                _ => None,
            })
            .collect();
        assert!(text.contains("<background_context>"));
        assert!(
                text.contains("UNIQUE_FORK_MARKER_abc123"),
                "distinctive parent token must appear in background: {text}"
            );
    } else {
        panic!("expected User background at [1]");
    }
}
#[test]
fn forked_initial_context_inherits_parent_across_reasoning() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("remember UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::Reasoning(fuigo_sampling_types::synthesized_reasoning_item(
                "deliberating",
            )),
            ConversationItem::assistant("ack"),
        ];
    let ctx = forked_initial_context(items);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert_eq!(ctx.prefix_len, Some(2));
    assert_eq!(ctx.conversation.len(), 2);
    if let ConversationItem::User(ref u) = ctx.conversation[1] {
        let text: String = u
            .content
            .iter()
            .filter_map(|p| match p {
                fuigo_sampling_types::conversation::ContentPart::Text { text } => {
                    Some(text.as_ref())
                }
                _ => None,
            })
            .collect();
        assert!(
                text.contains("<background_context>"),
                "background wrapper must be present: {text}"
            );
        assert!(
                text.contains("UNIQUE_FORK_MARKER_TEST"),
                "parent context must be inherited across the reasoning sibling: {text}"
            );
    } else {
        panic!("expected User background at [1]");
    }
}
#[test]
fn forked_initial_context_empty_fails_open_to_new() {
    let ctx = forked_initial_context(vec![]);
    assert_eq!(ctx.source, InitialContextSource::New);
    assert!(ctx.conversation.is_empty());
    assert!(ctx.copy_error.is_some());
}
#[test]
fn resume_vs_fork_helper_shapes_differ() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let resume_items = vec![
            ConversationItem::system("child system"),
            ConversationItem::user("prior subagent work"),
            ConversationItem::assistant("done"),
        ];
    let resumed = resume_initial_context(resume_items.clone(), false);
    let forked = forked_initial_context(resume_items);
    assert_eq!(resumed.source, InitialContextSource::Resumed);
    assert_eq!(forked.source, InitialContextSource::Forked);
    assert!(resumed.conversation.len() > forked.conversation.len());
    assert!(!matches!(
            resumed.conversation.get(1),
            Some(ConversationItem::User(u))
                if u.content.iter().any(|p| matches!(
                    p,
                    fuigo_sampling_types::conversation::ContentPart::Text { text }
                        if text.contains("<background_context>")
                ))
        ));
}
#[test]
fn forked_initial_context_applies_fork_filter_before_normalize() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("sys"),
            ConversationItem::user("complete user"),
            ConversationItem::assistant("complete asst"),
            ConversationItem::user("INCOMPLETE_TRAILING"),
        ];
    let ctx = forked_initial_context(items);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    if let ConversationItem::User(ref u) = ctx.conversation[1] {
        let text: String = u
            .content
            .iter()
            .filter_map(|p| match p {
                fuigo_sampling_types::conversation::ContentPart::Text { text } => {
                    Some(text.as_ref())
                }
                _ => None,
            })
            .collect();
        assert!(text.contains("complete user"));
        assert!(
                !text.contains("INCOMPLETE_TRAILING"),
                "fork_filter must truncate incomplete trailing turn: {text}"
            );
    } else {
        panic!("expected background user");
    }
}
#[test]
fn verbatim_fork_keeps_items_byte_for_byte_when_small() {
    use fuigo_sampling_types::conversation::{
        ContentPart, ConversationItem, SyntheticReason, UserItem,
    };
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("remember UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::User(UserItem {
                content: vec![ContentPart::Text {
                    text: "SYNTHETIC_KEEP_ME".into(),
                }],
                synthetic_reason: Some(SyntheticReason::SystemReminder),
                ..Default::default()
            }),
            ConversationItem::Reasoning(fuigo_sampling_types::synthesized_reasoning_item(
                "thinking",
            )),
            ConversationItem::assistant("ack"),
        ];
    let ctx = verbatim_or_normalize_fork(items, 256_000);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(
            ctx.verbatim_fork,
            "a small, complete-tail parent must mirror verbatim"
        );
    assert_eq!(ctx.prefix_len, Some(5));
    assert_eq!(ctx.conversation.len(), 5);
    assert!(matches!(ctx.conversation[0], ConversationItem::System(_)));
    assert!(matches!(
            ctx.conversation.last(),
            Some(ConversationItem::Assistant(_))
        ));
    let text_present = |needle: &str| {
        ctx
            .conversation
            .iter()
            .any(|i| {
                matches!(i, ConversationItem::User(u)
                    if u.content.iter().any(|p| matches!(p,
                        ContentPart::Text { text } if text.contains(needle))))
            })
    };
    assert!(
            text_present("UNIQUE_FORK_MARKER_TEST"),
            "marker must survive verbatim"
        );
    assert!(
            text_present("SYNTHETIC_KEEP_ME"),
            "synthetic-reason item must be preserved verbatim, NOT stripped"
        );
    assert!(
            ctx.conversation
                .iter()
                .any(|i| matches!(i, ConversationItem::User(u) if u.synthetic_reason.is_some())),
            "the synthetic_reason marker itself must remain in the verbatim mirror"
        );
    assert!(
            !text_present("<background_context>"),
            "verbatim fork must NOT summarize into a background blob"
        );
}
#[test]
fn verbatim_fork_falls_back_to_summary_on_incomplete_tail() {
    use fuigo_sampling_types::conversation::{
        AssistantItem, ContentPart, ConversationItem, ToolCall,
    };
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("q1 UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::assistant("a1"),
            ConversationItem::user("q2"),
            ConversationItem::Assistant(AssistantItem {
                content: String::new().into(),
                tool_calls: vec![ToolCall {
                    id: "tc1".into(),
                    name: "bash".into(),
                    arguments: "{}".into(),
                }],
                model_id: None,
                model_fingerprint: None,
                reasoning_effort: None,
                output_order: None,
            }),
        ];
    let ctx = verbatim_or_normalize_fork(items, 256_000);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(
            !ctx.verbatim_fork,
            "an incomplete (dangling tool call) tail must fall back to summary"
        );
    assert_eq!(ctx.prefix_len, Some(2));
    assert!(
            ctx.conversation.iter().any(|i| {
                matches!(i, ConversationItem::User(u)
                    if u.content.iter().any(|p| matches!(p,
                        ContentPart::Text { text } if text.contains("<background_context>"))))
            }),
            "summarized fallback must produce a background_context blob"
        );
}
#[test]
fn summarized_fork_is_not_a_verbatim_mirror() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let items = vec![
            ConversationItem::system("parent system prompt"),
            ConversationItem::user("turn one UNIQUE_FORK_MARKER_TEST"),
            ConversationItem::assistant("ack"),
        ];
    let ctx = verbatim_or_normalize_fork(items, 1);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(!ctx.verbatim_fork);
    let verbatim_mirror_fork = ctx.source == InitialContextSource::Forked
        && ctx.verbatim_fork;
    assert!(
            !verbatim_mirror_fork,
            "a summarized fork must NOT be treated as a verbatim mirror"
        );
}
#[test]
fn verbatim_fork_falls_back_to_summary_when_oversize() {
    use fuigo_sampling_types::conversation::{ContentPart, ConversationItem};
    let items = vec![
            ConversationItem::system("parent system"),
            ConversationItem::user("turn one UNIQUE_FORK_MARKER_TEST with some text"),
            ConversationItem::assistant("ack one"),
        ];
    let ctx = verbatim_or_normalize_fork(items, 1);
    assert_eq!(ctx.source, InitialContextSource::Forked);
    assert!(
            !ctx.verbatim_fork,
            "oversize parent must fall back to summary"
        );
    assert_eq!(ctx.prefix_len, Some(2));
    let has_blob = ctx
        .conversation
        .iter()
        .any(|i| {
            matches!(i, ConversationItem::User(u)
                if u.content.iter().any(|p| matches!(p,
                    ContentPart::Text { text } if text.contains("<background_context>"))))
        });
    assert!(
            has_blob,
            "oversize fallback must produce a background_context blob"
        );
}
#[test]
fn verbatim_fork_empty_after_filter_fails_open_to_new() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let items = vec![ConversationItem::user("/goal do the thing")];
    let ctx = verbatim_or_normalize_fork(items, 256_000);
    assert_eq!(ctx.source, InitialContextSource::New);
    assert!(!ctx.verbatim_fork);
    assert!(ctx.conversation.is_empty());
}
#[test]
fn forked_initial_context_system_only_fails_open_to_new() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let ctx = forked_initial_context(vec![ConversationItem::system("sys")]);
    assert_eq!(ctx.source, InitialContextSource::New);
    assert!(!ctx.verbatim_fork);
    assert!(ctx.conversation.is_empty());
    assert!(ctx.copy_error.is_some());
}
#[test]
fn fork_context_normalized_only_for_summarized() {
    assert!(!fork_context_normalized(
            &InitialContextSource::Forked,
            true
        ));
    assert!(fork_context_normalized(
            &InitialContextSource::Forked,
            false
        ));
    assert!(!fork_context_normalized(&InitialContextSource::New, false));
    assert!(!fork_context_normalized(
            &InitialContextSource::Resumed,
            false
        ));
    use fuigo_sampling_types::conversation::ConversationItem;
    let verbatim = verbatim_or_normalize_fork(
        vec![
                ConversationItem::system("sys"),
                ConversationItem::user("q"),
                ConversationItem::assistant("a"),
            ],
        256_000,
    );
    assert!(verbatim.verbatim_fork);
    assert!(!fork_context_normalized(
            &verbatim.source,
            verbatim.verbatim_fork
        ));
    let summarized = verbatim_or_normalize_fork(
        vec![
                ConversationItem::system("sys"),
                ConversationItem::user("q with text"),
                ConversationItem::assistant("a"),
            ],
        1,
    );
    assert!(!summarized.verbatim_fork);
    assert!(fork_context_normalized(
            &summarized.source,
            summarized.verbatim_fork
        ));
}
fn bootstrap_test_request(fork_context: bool) -> SubagentRequest {
    SubagentRequest {
        id: "bootstrap-test".into(),
        prompt: "plan".into(),
        description: "d".into(),
        subagent_type: "general-purpose".into(),
        parent_session_id: "parent".into(),
        parent_prompt_id: None,
        resume_from: None,
        cwd: None,
        runtime_overrides: Default::default(),
        run_in_background: false,
        surface_completion: false,
        await_to_completion: false,
        fork_context,
        owner: SubagentOwner::Task,
        cancel_token: CancellationToken::new(),
        tool_call_id: None,
    }
}
#[tokio::test]
async fn bootstrap_no_fork_is_new() {
    let req = bootstrap_test_request(false);
    let ctx = ctx_with_toggle(HashMap::new());
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_initial_context(
            &req,
            None,
            &ctx,
            &child,
            Path::new("/tmp"), None,
            "m",
            false,
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::New);
            assert!(ic.conversation.is_empty());
            assert!(ic.copy_error.is_none());
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
/// A woken child (`resume_from` == its own id) continues its own session dir
/// in place: no copy, the transcript on disk is the conversation, untouched.
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[tokio::test]
async fn bootstrap_same_session_resume_reads_transcript_in_place_without_copying() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let mut req = bootstrap_test_request(false);
    req.id = "child-boot-wake".into();
    req.resume_from = Some("child-boot-wake".into());
    let ctx = ctx_with_toggle(HashMap::new());
    let dir = tempfile::tempdir().expect("tempdir");
    let chat_file = dir
        .path()
        .join(crate::session::storage::CHAT_HISTORY_FILE);
    let mut chat = String::new();
    for item in [
        ConversationItem::system("sys"),
        ConversationItem::user("first turn"),
        ConversationItem::assistant("done"),
    ] {
        chat.push_str(&serde_json::to_string(&item).expect("serialize item"));
        chat.push('\n');
    }
    std::fs::write(&chat_file, &chat).expect("write chat history");
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot-wake"),
        cwd: "/tmp".into(),
    };
    let source = ResumeSourceData {
        subagent_id: "child-boot-wake".into(),
        subagent_type: "general-purpose".into(),
        persona: None,
        model_id: Some("m".into()),
        child_cwd: "/tmp".into(),
        worktree_path: None,
        snapshot_ref: None,
        child_session_id: "child-boot-wake".into(),
capability_mode: None,
    };
    let out = bootstrap_initial_context(
        &req,
        Some(&source),
        &ctx,
        &child,
        dir.path(), None,
        "m",
            false,
        super::resume_window::ResumeWindowPolicy {
            context_window: 128_000,
            auto_compact_threshold_percent: 85,
        },
    )
    .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Resumed);
            assert!(ic.copy_error.is_none());
            assert_eq!(ic.conversation.len(), 3, "{:?}", ic.conversation);
            assert!(matches!(ic.conversation[1], ConversationItem::User(_)));
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("in-place resume must not abort: {m}"),
    }
    assert_eq!(
        std::fs::read_to_string(&chat_file).expect("chat history still readable"),
        chat,
        "the session's own transcript must not be rewritten"
    );
}

#[tokio::test]
async fn bootstrap_fork_without_parent_fails_open() {
    let req = bootstrap_test_request(true);
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.parent_chat_state = None;
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot2"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_initial_context(
            &req,
            None,
            &ctx,
            &child,
            Path::new("/tmp"), None,
            "m",
            false,
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::New);
            assert!(ic.copy_error.is_some());
        }
        BootstrapInitialContext::ResumeAbort(m) => {
            panic!("fork must fail open, not abort: {m}")
        }
    }
}
#[tokio::test]
async fn bootstrap_fork_live_parent_chat_state_is_forked_with_marker() {
    use fuigo_sampling_types::conversation::ConversationItem;
    const MARKER: &str = "UNIQUE_LIVE_FORK_MARKER_xyz789";
    let req = bootstrap_test_request(true);
    let mut ctx = ctx_with_toggle(HashMap::new());
    let chat = spawn_test_parent_chat_state("grok-4.5");
    chat.replace_conversation(
        vec![
            ConversationItem::system("parent system"),
            ConversationItem::user(format!("{MARKER} implement multi-repo fix")),
            ConversationItem::assistant("noted the multi-repo work"),
        ],
    );
    ctx.parent_chat_state = Some(chat);
    ctx.parent_session_info = None;
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot-live"),
        cwd: "/tmp".into(),
    };
    let out = bootstrap_initial_context(
            &req,
            None,
            &ctx,
            &child,
            Path::new("/tmp"), None,
            "m",
            false,
            super::resume_window::ResumeWindowPolicy {
                context_window: 128_000,
                auto_compact_threshold_percent: 85,
            },
        )
        .await;
    match out {
        BootstrapInitialContext::Ready(ic) => {
            assert_eq!(ic.source, InitialContextSource::Forked);
            assert!(ic.copy_error.is_none());
            assert!(
                    ic.verbatim_fork,
                    "small complete-tail parent must mirror verbatim"
                );
            assert_eq!(ic.conversation.len(), 3);
            assert_eq!(ic.prefix_len, Some(3));
            assert!(matches!(ic.conversation[0], ConversationItem::System(_)));
            assert!(matches!(ic.conversation[1], ConversationItem::User(_)));
            assert!(matches!(ic.conversation[2], ConversationItem::Assistant(_)));
            let text: String = ic
                .conversation
                .iter()
                .filter_map(|item| match item {
                    ConversationItem::User(u) => {
                        Some(
                            u
                                .content
                                .iter()
                                .filter_map(|p| match p {
                                    fuigo_sampling_types::conversation::ContentPart::Text {
                                        text,
                                    } => Some(text.as_ref()),
                                    _ => None,
                                })
                                .collect::<String>(),
                        )
                    }
                    _ => None,
                })
                .collect();
            assert!(
                    text.contains(MARKER),
                    "live parent marker must appear verbatim: {text}"
                );
            assert!(
                    !text.contains("<background_context>"),
                    "verbatim mirror must NOT wrap items in a background_context blob: {text}"
                );
        }
        BootstrapInitialContext::ResumeAbort(m) => panic!("unexpected abort: {m}"),
    }
}
#[tokio::test]
async fn copy_session_data_preserves_parent_chat_history() {
    use crate::sampling::ConversationItem;
    use crate::session::storage::StorageAdapter;
    use crate::session::storage::jsonl::JsonlStorageAdapter;
    let tmp = tempfile::TempDir::new().unwrap();
    let root = tmp.path();
    let adapter = JsonlStorageAdapter::with_root(root.to_path_buf());
    let parent_info = SessionInfo {
        id: acp::SessionId::new("parent-fork-test"),
        cwd: "/workspace".to_string(),
    };
    adapter.init_session(&parent_info, acp::ModelId::new("test-model")).await.unwrap();
    adapter
        .append_chat_message(&parent_info, &ConversationItem::user("What files?"))
        .await
        .unwrap();
    adapter
        .append_chat_message(&parent_info, &ConversationItem::assistant("listed"))
        .await
        .unwrap();
    let child_info = SessionInfo {
        id: acp::SessionId::new("child-fork-test"),
        cwd: "/workspace".to_string(),
    };
    let result = adapter
        .copy_session_data_sync(
            &parent_info,
            &child_info,
            crate::session::storage::CopySessionOptions {
                parent_session_id: Some("parent-fork-test".to_string()),
                new_model_id: Some("test-model".to_string()),
                session_kind: Some("subagent_fork".to_string()),
                fork_context_source: Some("forked".to_string()),
                copy_plan_state: false,
                copy_plan_mode_state: false,
                copy_signals: false,
                copy_usage: false,
                copy_tool_state: false,
                fork_filter: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert!(result.chat_messages_copied > 0, "should copy chat history");
    let child_data = adapter.load_session(&child_info, crate::session::storage::Access::Reader).await.unwrap();
    assert_eq!(
            child_data.summary.session_kind.as_deref(),
            Some("subagent_fork")
        );
    assert_eq!(
            child_data.summary.fork_context_source.as_deref(),
            Some("forked")
        );
    assert_eq!(
            child_data.summary.parent_session_id.as_deref(),
            Some("parent-fork-test")
        );
    assert!(
            !child_data.chat_history.is_empty(),
            "child should have inherited parent chat history"
        );
}
fn make_validation_ctx(toggle: HashMap<String, bool>) -> SubagentValidationContext {
    SubagentValidationContext {
        parent_cwd: PathBuf::from("/tmp"),
        subagent_toggle: toggle,
        ..Default::default()
    }
}
#[test]
fn validate_subagent_type_returns_ok_for_known_enabled_agent() {
    let ctx = make_validation_ctx(HashMap::new());
    let outcome = validate_subagent_type("explore", &ctx);
    assert!(
            matches!(outcome, SubagentValidateTypeOutcome::Ok),
            "expected Ok, got {outcome:?}",
        );
}
#[test]
fn validate_subagent_type_returns_unknown_for_invented_type() {
    let ctx = make_validation_ctx(HashMap::new());
    let outcome = validate_subagent_type("totally-invented-agent-name", &ctx);
    match outcome {
        SubagentValidateTypeOutcome::Unknown { available } => {
            for expected in ["general-purpose", "explore", "plan"] {
                assert!(
                        available.iter().any(|n| n == expected),
                        "available list must include built-in {expected:?}: {available:?}",
                    );
            }
            let mut sorted = available.clone();
            sorted.sort();
            assert_eq!(available, sorted, "available must be sorted");
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_returns_disabled_when_toggled_off() {
    let toggle = HashMap::from([("explore".to_string(), false)]);
    let ctx = make_validation_ctx(toggle);
    let outcome = validate_subagent_type("explore", &ctx);
    assert!(
            matches!(outcome, SubagentValidateTypeOutcome::Disabled),
            "expected Disabled, got {outcome:?}",
        );
}
#[test]
fn validate_subagent_type_returns_not_allowed_when_outside_allow_list() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.allowed_subagent_types = Some(vec!["plan".to_string()]);
    let outcome = validate_subagent_type("explore", &ctx);
    match outcome {
        SubagentValidateTypeOutcome::NotAllowed { allowed } => {
            assert_eq!(allowed, vec!["plan".to_string()]);
        }
        other => panic!("expected NotAllowed, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_allow_list_is_case_insensitive() {
    for (requested, allowed) in [
        ("explore", vec!["EXPLORE".to_string()]),
        ("EXPLORE", vec!["explore".to_string()]),
        ("Explore", vec!["eXpLoRe".to_string()]),
        ("explore", vec!["plan".to_string(), "EXPLORE".to_string()]),
    ] {
        let mut ctx = make_validation_ctx(HashMap::new());
        ctx.cli_agent_names = vec![requested.to_string()];
        ctx.allowed_subagent_types = Some(allowed.clone());
        assert!(
                matches!(
                    validate_subagent_type(requested, &ctx),
                    SubagentValidateTypeOutcome::Ok,
                ),
                "{requested:?} should be permitted by allow-list {allowed:?}",
            );
    }
}
#[test]
fn validate_subagent_type_unknown_includes_cli_agents_in_available() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.cli_agent_names = vec!["user-defined-agent".to_string()];
    match validate_subagent_type("invented", &ctx) {
        SubagentValidateTypeOutcome::Unknown { available } => {
            assert!(
                    available.iter().any(|n| n == "user-defined-agent"),
                    "cli agent name missing from available list: {available:?}",
                );
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_unknown_dedupes_cli_against_builtins() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.cli_agent_names = vec!["explore".to_string()];
    match validate_subagent_type("invented", &ctx) {
        SubagentValidateTypeOutcome::Unknown { available } => {
            let count = available.iter().filter(|n| n.as_str() == "explore").count();
            assert_eq!(count, 1, "explore must appear once: {available:?}");
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_unknown_omits_disabled_types_from_available_list() {
    let toggle = HashMap::from([("explore".to_string(), false)]);
    let ctx = make_validation_ctx(toggle);
    match validate_subagent_type("explor", &ctx) {
        SubagentValidateTypeOutcome::Unknown { available } => {
            assert!(
                    !available.iter().any(|n| n == "explore"),
                    "disabled type must not appear in available: {available:?}",
                );
            assert!(
                    available.iter().any(|n| n == "general-purpose"),
                    "non-disabled built-ins must still appear: {available:?}",
                );
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
#[test]
fn validate_subagent_type_recognizes_cli_agent_by_name() {
    let mut ctx = make_validation_ctx(HashMap::new());
    ctx.cli_agent_names = vec!["user-defined".to_string()];
    assert!(matches!(
            validate_subagent_type("user-defined", &ctx),
            SubagentValidateTypeOutcome::Ok,
        ));
}
#[test]
fn summarize_tool_config_uses_name_override_and_strips_namespace() {
    use fuigo_tools::registry::types::{ToolConfig, ToolServerConfig};
    use fuigo_tools::types::tool::ToolKind;
    let mut read = ToolConfig::from_id("FuigoBuild:read_file");
    read.kind = Some(ToolKind::Read);
    let mut read_dup = ToolConfig::from_id("Codex:read_file");
    read_dup.kind = Some(ToolKind::Read);
    read_dup.name_override = Some("codex_read".to_string());
    let mut grep = ToolConfig::from_id("OpenCode:grep");
    grep.kind = Some(ToolKind::Search);
    grep.name_override = Some("alt_grep".to_string());
    let mcp = ToolConfig::from_id("MCP:custom");
    let config = ToolServerConfig {
        tools: vec![read, read_dup, grep, mcp],
        behavior_preset: None,
    };
    let summary = summarize_tool_config(&config);
    assert_eq!(
            summary.tool_names.get(&ToolKind::Read).unwrap(),
            "read_file"
        );
    assert_eq!(
            summary.tool_names.get(&ToolKind::Search).unwrap(),
            "alt_grep"
        );
    assert!(summary.can_read && summary.can_search && !summary.can_execute);
    assert_eq!(summary.tool_names.len(), 2);
}
#[test]
fn describe_subagent_type_unknown_returns_sorted_available() {
    let ctx = ctx_with_toggle(HashMap::new());
    match describe_subagent_type("totally-invented-type", None, &ctx) {
        SubagentDescribeOutcome::Unknown { available } => {
            let mut sorted = available.clone();
            sorted.sort();
            assert_eq!(available, sorted, "available must be sorted");
            assert!(available.iter().any(|n| n == "general-purpose"));
        }
        other => panic!("expected Unknown, got {other:?}"),
    }
}
/// Regression guard for the DEFAULT fuigo-build host, the primary `/goal` host.
/// There the only `general-purpose` tool that edits files is `search_replace` (`ToolKind::Edit`).
/// The `write` tool (`ToolKind::Write`) is only injected later, so the pre-injection describe probe never lists it.
/// The planner gate must therefore key on the Edit capability.
#[test]
fn describe_default_host_general_purpose_has_edit_not_write() {
    use fuigo_tools::types::tool::ToolKind;
    let ctx = ctx_with_toggle(HashMap::new());
    let SubagentDescribeOutcome::Ok(summary) = describe_subagent_type(
        "general-purpose",
        None,
        &ctx,
    ) else {
        panic!("expected Ok for default-host general-purpose");
    };
    assert!(summary.can_read, "default host reads (read_file)");
    assert!(
            summary.tool_names.contains_key(&ToolKind::Edit),
            "default host's file-mutator is search_replace (Edit): {:?}",
            summary.tool_names,
        );
    assert!(
            !summary.tool_names.contains_key(&ToolKind::Write),
            "the injection-only `write` tool must NOT be in the pre-injection probe",
        );
}
/// An `agent_type` that does not resolve to a harness `AgentDefinition` reports `Unknown`.
/// The `/goal` resolver maps that to a `ToolsetUnknown` fail-open to the session harness.
#[test]
fn goal_harness_override_unresolvable_returns_unknown() {
    let ctx = ctx_with_toggle(HashMap::new());
    match describe_subagent_type(
        "general-purpose",
        Some("totally-bogus-harness"),
        &ctx,
    ) {
        SubagentDescribeOutcome::Unknown { .. } => {}
        other => {
            panic!("an unresolvable harness override must fail open as Unknown: {other:?}")
        }
    }
}
/// The model fallback only fires for a strict harness.
/// A custom profile running a stock/vision model leaves subagents on the default harness, so they keep native image input.
#[test]
fn subagent_keeps_default_flavor_when_parent_model_is_non_strict() {
    use fuigo_agent::config::BuiltinAgentName;
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.parent_agent_name = Some("ai-oncall-bot".to_string());
    ctx.parent_model_agent_type = Some(
        BuiltinAgentName::FuigoBuildPlan.as_ref().to_string(),
    );
    let mut def = resolve_agent_definition("general-purpose", &ctx).expect("resolves");
    resolve_subagent_toolset("general-purpose", None, &ctx, &mut def);
    assert!(
            !crate::session::is_cursor_user_template(&def.user_message_template),
            "a non-strict parent model must leave subagents on the default harness",
        );
}
fn test_gcs_context(ctx: &SubagentSpawnContext) -> GcsUploadContext {
    GcsUploadContext {
        bucket_url: None,
        upload_method: None,
        model_id: None,
        cwd: None,
        isolation_mode: None,
        capability_mode: None,
        reasoning_effort: None,
        role_name: None,
        parent_prompt_id: None,
        depth: 0,
        auth_manager: ctx.auth_manager.clone(),
    }
}
#[tokio::test]
async fn cancel_pending_shell_child_presents_one_cancelled_finish() {
    let mut ctx = ctx_with_toggle(HashMap::new());
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    ctx.parent_cmd_tx = Some(parent_cmd_tx);
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let (gateway, mut gateway_rx) = test_gateway_with_receiver();
    let request = auto_wake_test_request("promote-cancel");
    let meta_dir = tempfile::tempdir().expect("meta dir");
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            SessionThread::from_handle(std::thread::spawn(|| {})),
            &ctx.workspace_ops,
            &request.id,
            &acp::SessionId::new(request.id.clone()),
            &SubagentRecords::fixture(meta_dir.path()),
            None,
            false,
            42,
            &test_gcs_context(&ctx),
            UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT,
            UnpromotedChildDisposition::Cancelled,
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(result.cancelled);
    assert!(!result.success);
    let mut completion_data = ShellCompletionData::from_context(&ctx);
    completion_data.spawned_notification_emitted = true;
    let completion = ChildCompletion {
        request,
        result,
        completion_data,
        disposition: CompletionDisposition {
            foreground_delivered: false,
            backgrounded: false,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: false,
        },
    };
    let will_wake = will_wake_for(&completion);
    present_child_completion(completion, &gateway, will_wake);
    let mut persisted = 0;
    while let Ok(command) = parent_cmd_rx.try_recv() {
        if matches!(
                command,
                SessionCommand::FuigoSessionNotification {
                    notification: SessionNotification {
                        update: SessionUpdate::SubagentFinished { status, .. },
                        ..
                    }
                } if status == "cancelled"
            ) {
            persisted += 1;
        }
    }
    assert_eq!(persisted, 1);
    let mut live = 0;
    while let Ok(message) = gateway_rx.try_recv() {
        if matches!(
                message,
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args)
                    if args.request.params.get().contains("\"status\":\"cancelled\"")
            ) {
            live += 1;
        }
    }
    assert_eq!(live, 1);
}
async fn run_promote_cancel_with_worktree(
    worktree: &Path,
    worktree_freshly_created: bool,
) {
    let ctx = ctx_with_toggle(HashMap::new());
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let meta_dir = tempfile::tempdir().expect("meta dir");
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            SessionThread::from_handle(std::thread::spawn(|| {})),
            &ctx.workspace_ops,
            "worktree-cancel",
            &acp::SessionId::new("worktree-cancel"),
            &SubagentRecords::fixture(meta_dir.path()),
            Some(worktree),
            worktree_freshly_created,
            42,
            &test_gcs_context(&ctx),
            UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT,
            UnpromotedChildDisposition::Cancelled,
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(result.cancelled);
}
/// A pending cancel removes a freshly-created worktree but preserves a resumed child worktree owned by its source.
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[tokio::test]
async fn cancel_pending_at_promote_removes_fresh_worktree_preserves_resumed() {
    fuigo_test_utils::require_git!();
    use fuigo_test_utils::git::{git_commit_all, init_git_repo};
    let temp = tempfile::TempDir::new().unwrap();
    let repo = temp.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    init_git_repo(&repo);
    std::fs::write(repo.join("tracked.txt"), "original").unwrap();
    git_commit_all(&repo, "initial");
    let fresh = temp.path().join("subagent-fresh");
    fuigo_fast_worktree::WorktreeBuilder::new(&repo, &fresh)
        .standalone(true)
        .create()
        .unwrap();
    assert!(fresh.exists());
    run_promote_cancel_with_worktree(&fresh, true).await;
    assert!(
            !fresh.exists(),
            "freshly-created worktree must be removed on pending-kill"
        );
    let resumed = temp.path().join("subagent-resumed");
    fuigo_fast_worktree::WorktreeBuilder::new(&repo, &resumed)
        .standalone(true)
        .create()
        .unwrap();
    std::fs::write(resumed.join("tracked.txt"), "source edit").unwrap();
    assert!(resumed.exists());
    run_promote_cancel_with_worktree(&resumed, false).await;
    assert!(
            resumed.exists(),
            "resumed subagent's reused worktree must be preserved (source owns it)"
        );
    assert_eq!(
            std::fs::read_to_string(resumed.join("tracked.txt")).unwrap(),
            "source edit",
            "the source's working state must be left untouched"
        );
}
fn running_meta_json(id: &str) -> String {
    format!(
            r#"{{
                "subagent_id": "{id}",
                "parent_session_id": "test-parent",
                "child_session_id": "{id}",
                "subagent_type": "explore",
                "description": "",
                "prompt": "",
                "status": "running",
                "started_at": "2026-01-01T00:00:00Z"
            }}"#
        )
}
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[tokio::test]
async fn unproven_thread_exit_preserves_fresh_worktree() {
    let ctx = ctx_with_toggle(HashMap::new());
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let meta_dir = tempfile::tempdir().expect("meta dir");
    std::fs::write(meta_dir.path().join("meta.json"), running_meta_json("unproven-exit"))
        .expect("write running meta");
    let worktree = tempfile::tempdir().expect("worktree");
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let thread = SessionThread::from_handle(
        std::thread::spawn(move || {
            let _ = hold_rx.recv();
        }),
    );
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            thread,
            &ctx.workspace_ops,
            "unproven-exit",
            &acp::SessionId::new("unproven-exit"),
            &SubagentRecords::fixture(meta_dir.path()),
            Some(worktree.path()),
            true,
            42,
            &test_gcs_context(&ctx),
            std::time::Duration::ZERO,
            UnpromotedChildDisposition::Cancelled,
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(result.cancelled);
    assert!(
            worktree.path().exists(),
            "worktree must stay when actor exit is not proven"
        );
    let meta: SubagentMeta = serde_json::from_str(
            &std::fs::read_to_string(meta_dir.path().join("meta.json"))
                .expect("read meta"),
        )
        .expect("parse meta");
    assert_eq!(meta.status, "cancelled");
    assert!(meta.completed_at.is_some());
    assert_eq!(meta.error.as_deref(), Some("Subagent was cancelled"));
    drop(hold_tx);
}
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[tokio::test]
async fn startup_admission_timeout_is_failed_not_cancelled() {
    let mut ctx = ctx_with_toggle(HashMap::new());
    let (parent_cmd_tx, mut parent_cmd_rx) = mpsc::unbounded_channel();
    ctx.parent_cmd_tx = Some(parent_cmd_tx);
    let (child_cmd_tx, mut child_cmd_rx) = mpsc::unbounded_channel();
    let (gateway, mut gateway_rx) = test_gateway_with_receiver();
    let request = auto_wake_test_request("promote-timeout");
    let meta_dir = tempfile::tempdir().expect("meta dir");
    std::fs::write(meta_dir.path().join("meta.json"), running_meta_json(&request.id))
        .expect("write running meta");
    let result = cancel_pending_shell_child(
            &child_cmd_tx,
            SessionThread::from_handle(std::thread::spawn(|| {})),
            &ctx.workspace_ops,
            &request.id,
            &acp::SessionId::new(request.id.clone()),
            &SubagentRecords::fixture(meta_dir.path()),
            None,
            false,
            42,
            &test_gcs_context(&ctx),
            UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT,
            UnpromotedChildDisposition::AdmissionTimedOut,
        )
        .await;
    assert!(matches!(child_cmd_rx.try_recv(), Ok(SessionCommand::Cancel(_))));
    assert!(matches!(
            child_cmd_rx.try_recv(),
            Ok(SessionCommand::Shutdown(_))
        ));
    assert!(!result.cancelled);
    assert!(!result.success);
    assert_eq!(result.status(), "failed");
    assert_eq!(
            result.error.as_deref(),
            Some("Subagent initial prompt was not admitted before the deadline")
        );
    let meta: SubagentMeta = serde_json::from_str(
            &std::fs::read_to_string(meta_dir.path().join("meta.json"))
                .expect("read meta"),
        )
        .expect("parse meta");
    assert_eq!(meta.status, "failed");
    let mut completion_data = ShellCompletionData::from_context(&ctx);
    completion_data.spawned_notification_emitted = true;
    let completion = ChildCompletion {
        request,
        result,
        completion_data,
        disposition: CompletionDisposition {
            foreground_delivered: false,
            backgrounded: false,
            waiter_delivered: false,
            explicitly_killed: false,
            should_surface: false,
        },
    };
    let will_wake = will_wake_for(&completion);
    present_child_completion(completion, &gateway, will_wake);
    let mut persisted = 0;
    while let Ok(command) = parent_cmd_rx.try_recv() {
        if matches!(
                command,
                SessionCommand::FuigoSessionNotification {
                    notification: SessionNotification {
                        update: SessionUpdate::SubagentFinished { status, .. },
                        ..
                    }
                } if status == "failed"
            ) {
            persisted += 1;
        }
    }
    assert_eq!(persisted, 1);
    let mut live = 0;
    while let Ok(message) = gateway_rx.try_recv() {
        if matches!(
                message,
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args)
                    if args.request.params.get().contains("\"status\":\"failed\"")
            ) {
            live += 1;
        }
    }
    assert_eq!(live, 1);
}
pub(super) fn test_model_entry(model_id: &str) -> crate::agent::config::ModelEntry {
    crate::agent::config::ModelEntry {
        info: crate::agent::config::ModelInfo {
            upstream_model: None,
            upstream_provider: None,
            user_selectable: true,
            id: None,
            model_family: None,
            model: model_id.to_string(),
            base_url: String::new(),
            name: None,
            description: None,
            max_completion_tokens: None,
            temperature: None,
            top_p: None,
            api_backend: Default::default(),
            auth_scheme: Default::default(),
            extra_headers: Default::default(),
            query_params: Default::default(),
            env_http_headers: Default::default(),
            context_window: std::num::NonZeroU64::new(256_000).unwrap(),
            max_request_bytes: None,
            context_windows: Vec::new(),
            notice: None,
            auto_compact_threshold_percent: None,
            system_prompt_label: None,
            use_concise: false,
            agent_type: crate::agent::config::default_agent_type(),
            agent_type_inferred: false,
            inference_idle_timeout_secs: None,
            max_retries: None,
            subagent_rate_limit_max_attempts: None,
            hidden: false,
            supported_in_api: true,
            reasoning_effort: None,
            supports_reasoning_effort: false,
            reasoning_efforts: Vec::new(),
            supports_backend_search: false,
            programmatic_tool_calling: false,
            compactions_remaining: None,
            compaction_at_tokens: None,
            show_model_fingerprint: false,
            price: None,
            stream_tool_calls: None,
            laziness_detector: crate::agent::config::LazinessDetectorPerModelConfig::default(),
            window_unknown: false,
            window_user: false,
            variants: Vec::new(),
            rate_limit_retry_threshold: None,
            reasoning_summary: None,
        },
        api_key: None,
        env_key: None,
        auth_provider: None,
        api_base_url: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
    }
}
fn byok_model_entry(model_id: &str) -> crate::agent::config::ModelEntry {
    crate::agent::config::ModelEntry {
        api_key: Some("byok-key".to_string()),
        ..test_model_entry(model_id)
    }
}
#[test]
fn subagent_auth_type_rule() {
    use crate::agent::auth_method::{CACHED_TOKEN_AUTH_METHOD_ID, FUIGO_API_KEY_METHOD_ID};
    use fuigo_chat_state::AuthType;
    let session = acp::AuthMethodId::new(CACHED_TOKEN_AUTH_METHOD_ID);
    let api_key = acp::AuthMethodId::new(FUIGO_API_KEY_METHOD_ID);
    let byok = byok_model_entry("fuigo-byok");
    let plain = test_model_entry("fuigo-plain");
    assert_eq!(
            super::subagent_auth_type(Some(&byok), &session),
            AuthType::ApiKey
        );
    assert_eq!(
            super::subagent_auth_type(Some(&byok), &api_key),
            AuthType::ApiKey
        );
    assert_eq!(
            super::subagent_auth_type(Some(&plain), &session),
            AuthType::SessionToken,
        );
    assert_eq!(
            super::subagent_auth_type(Some(&plain), &api_key),
            AuthType::ApiKey
        );
    assert_eq!(
            super::subagent_auth_type(None, &session),
            AuthType::SessionToken
        );
    assert_eq!(super::subagent_auth_type(None, &api_key), AuthType::ApiKey);
}
#[test]
fn fresh_tool_model_accepts_visible_key_and_internal_id() {
    let mut models = indexmap::IndexMap::new();
    models.insert("grok-3".to_string(), test_model_entry("grok-3-2025-02-15"));
    assert!(
            super::handle_request::task_model_override_error(
                Some("grok-3"),
                ModelOverrideProvenance::Tool,
                false,
                &models,
                false,
            )
            .is_none(),
            "key lookup should succeed"
        );
    assert!(
            super::handle_request::task_model_override_error(
                Some("grok-3-2025-02-15"),
                ModelOverrideProvenance::Tool,
                false,
                &models,
                false,
            )
            .is_none(),
            "info().model lookup should succeed"
        );
}
#[test]
fn fresh_tool_model_rejects_unavailable_exact_key_over_visible_slug_collision() {
    let mut models = indexmap::IndexMap::new();
    models.insert("visible-alias".to_string(), test_model_entry("collision"));
    let mut unavailable_exact = test_model_entry("hidden-internal");
    unavailable_exact.info.hidden = true;
    models.insert("collision".to_string(), unavailable_exact);
    assert_eq!(
            super::handle_request::task_model_override_error(
                Some("collision"),
                ModelOverrideProvenance::Tool,
                false,
                &models,
                false,
            )
            .as_deref(),
            Some(
                "Unknown Task.model slug 'collision'. Valid model slugs: visible-alias. \
                 Omit `model` to inherit the parent model."
            ),
            "validation must inspect the unavailable exact-key entry selected by execution"
        );
}
#[test]
fn fresh_tool_model_rejects_unavailable_first_slug_collision() {
    let mut models = indexmap::IndexMap::new();
    let mut unavailable_first = test_model_entry("shared-routing-slug");
    unavailable_first.info.user_selectable = false;
    models.insert("blocked-first".to_string(), unavailable_first);
    models.insert("visible-second".to_string(), test_model_entry("shared-routing-slug"));
    assert_eq!(
            super::handle_request::task_model_override_error(
                Some("shared-routing-slug"),
                ModelOverrideProvenance::Tool,
                false,
                &models,
                false,
            )
            .as_deref(),
            Some(
                "Unknown Task.model slug 'shared-routing-slug'. Valid model slugs: \
                 visible-second. Omit `model` to inherit the parent model."
            ),
            "validation must inspect the first routing-slug entry selected by execution"
        );
}
#[test]
fn fresh_tool_model_rejects_unknown_and_nonavailable_entries() {
    let mut models = indexmap::IndexMap::new();
    models.insert("zeta".to_string(), test_model_entry("zeta-internal"));
    let mut hidden = test_model_entry("hidden-internal");
    hidden.info.hidden = true;
    models.insert("hidden".to_string(), hidden);
    let mut not_selectable = test_model_entry("disabled-internal");
    not_selectable.info.user_selectable = false;
    models.insert("disabled".to_string(), not_selectable);
    let mut oauth_only = test_model_entry("oauth-only-internal");
    oauth_only.info.supported_in_api = false;
    models.insert("oauth-only".to_string(), oauth_only);
    models.insert("alpha".to_string(), test_model_entry("alpha-internal"));
    for requested in [
        "stale-model",
        "hidden",
        "hidden-internal",
        "disabled",
        "disabled-internal",
        "oauth-only",
        "oauth-only-internal",
    ] {
        let error = super::handle_request::task_model_override_error(
                Some(requested),
                ModelOverrideProvenance::Tool,
                false,
                &models,
                false,
            )
            .unwrap();
        assert_eq!(
                error,
                format!(
                    "Unknown Task.model slug '{requested}'. Valid model slugs: alpha, zeta. \
                     Omit `model` to inherit the parent model."
                )
            );
        assert!(!error.contains("fuigo models"));
    }
    assert!(
            super::handle_request::task_model_override_error(
                Some("oauth-only"),
                ModelOverrideProvenance::Tool,
                false,
                &models,
                true,
            )
            .is_none(),
            "OAuth-only model should resolve for session auth"
        );
}
#[test]
fn resumed_tool_model_override_is_ignored() {
    let empty = indexmap::IndexMap::new();
    assert!(
            super::handle_request::task_model_override_error(
                Some("stale-model"),
                ModelOverrideProvenance::Tool,
                true,
                &empty,
                false,
            )
            .is_none(),
            "resume must preserve source-model pinning"
        );
}
#[test]
fn harness_model_override_keeps_internal_fallback_behavior() {
    let empty = indexmap::IndexMap::new();
    assert!(
            super::handle_request::task_model_override_error(
                Some("internal-model"),
                ModelOverrideProvenance::Harness,
                false,
                &empty,
                false,
            )
            .is_none(),
            "internal role/config pins must retain downstream soft fallback"
        );
}
#[test]
fn normalize_forked_context_empty_parent() {
    use fuigo_sampling_types::conversation::ConversationItem;
    let items = vec![ConversationItem::system("sys prompt")];
    let (conv, prefix_len) = fuigo_subagent_resolution::context::normalize_forked_context(
        items,
    );
    assert_eq!(conv.len(), 1);
    assert_eq!(prefix_len, 1);
    assert!(matches!(conv[0], ConversationItem::System(_)));
}
fn test_sampling_config(model_slug: &str) -> fuigo_sampling_types::SamplingConfig {
    use std::num::NonZeroU64;
    fuigo_sampling_types::SamplingConfig {
        base_url: "https://api.test/v1".to_string(),
        model: model_slug.to_string(),
        max_completion_tokens: None,
        temperature: None,
        top_p: None,
        max_retries: None,
        api_backend: Default::default(),
        extra_headers: Default::default(),
        query_params: Default::default(),
        env_http_headers: Default::default(),
        context_window: NonZeroU64::new(256_000).expect("non-zero context window"),
        max_request_bytes: None,
        reasoning_effort: None,
        stream_tool_calls: None,
        mtls_cert_dir: None,
        prompt_cache_ttl: None,
        rate_limit_retry_threshold: None,
        reasoning_summary: None,
    }
}
fn spawn_test_parent_chat_state(model_slug: &str) -> fuigo_chat_state::ChatStateHandle {
    let (mock, _persistence_rx) = fuigo_chat_state::MockChatPersistence::new();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let token = tokio_util::sync::CancellationToken::new();
    fuigo_chat_state::ChatStateActor::spawn(
        vec![],
        test_sampling_config(model_slug),
        Box::new(mock),
        event_tx,
        token,
    )
}
mod rest;
mod p42_session_delivery;
mod worktree_abort;
#[tokio::test]
async fn join_worker_task_resumes_worker_panics() {
    let inner = super::worker_runtime()
        .expect("worker runtime")
        .spawn(async { panic!("worker boom") });
    let err = tokio::spawn(join_worker_task::<()>(inner))
        .await
        .expect_err("panic must propagate out of join_worker_task");
    assert!(err.is_panic());
}
#[tokio::test]
async fn join_worker_task_drop_aborts_worker() {
    struct SendOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
    impl Drop for SendOnDrop {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let inner = super::worker_runtime()
        .expect("worker runtime")
        .spawn(async move {
            let _probe = SendOnDrop(Some(dropped_tx));
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
    started_rx.await.expect("worker started");
    let mut fut = Box::pin(join_worker_task::<()>(inner));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(
            std::future::Future::poll(fut.as_mut(), &mut cx).is_pending(),
            "worker is pending until aborted"
        );
    drop(fut);
    tokio::time::timeout(std::time::Duration::from_secs(5), dropped_rx)
        .await
        .expect("abort must reach the worker task")
        .expect("drop probe fires on abort");
}
#[test]
fn subagent_completed_prompt_carries_an_explicit_origin() {
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCommand>();
    let reservations = fuigo_tools::reminders::task_completion::TaskCompletionReservations::default();
    let request = auto_wake_test_request("sa-origin");
    let result = SubagentResult {
        success: true,
        subagent_id: "sa-origin".into(),
        child_session_id: "sa-origin".into(),
        ..Default::default()
    };
    reservations.reserve("sa-origin".into());
    inject_subagent_completed_prompt(InjectParams {
        subagent_id: "sa-origin",
        result: &result,
        request: &request,
        task_completion_reservations: &Some(reservations),
        parent_cmd_tx: Some(&cmd_tx),
        task_output_tool_name: "get_command_or_subagent_output",
        scheduler_delete_tool_name: None,
        scheduler_create_tool_name: None,
        synthetic_trace_tx: &None,
        goal_loop_active: &std::sync::atomic::AtomicBool::new(false),
    });
    let SessionCommand::Prompt { origin, .. } = cmd_rx.try_recv().expect("expected synthetic Prompt") else {
        panic!("expected SessionCommand::Prompt");
    };
    assert_eq!(
        origin,
        crate::session::PromptOrigin::SubagentCompleted { subagent_id: "sa-origin".into(), origin_prompt_id: None }
    );
}

#[tokio::test]
#[allow(clippy::disallowed_methods, reason = "temporary worktree fixtures")]
async fn killed_pending_child_keeps_a_hook_worktree() {
    if fuigo_test_support::env::rerun_in_own_process() { return; }
    let _home = fuigo_test_support::FuigoHome::new();
    let ctx = ctx_with_toggle(HashMap::new());
    let (tx, _rx) = mpsc::unbounded_channel();
    let tree = tempfile::tempdir().unwrap();
    let meta = tempfile::tempdir().unwrap();
    std::fs::write(tree.path().join("sentinel"), "keep").unwrap();
    session::worktree::open_db().unwrap().register_hook_path(tree.path(), meta.path(), None).unwrap();
    let result = cancel_pending_shell_child(
        &tx, SessionThread::from_handle(std::thread::spawn(|| {})), &ctx.workspace_ops, "pending",
        &acp::SessionId::new("pending"), &SubagentRecords::fixture(meta.path()), Some(tree.path()), true,
        42, &test_gcs_context(&ctx), UNPROMOTED_SESSION_THREAD_EXIT_TIMEOUT, UnpromotedChildDisposition::Cancelled,
    ).await;
    assert!(result.cancelled);
    assert!(tree.path().join("sentinel").exists());
}

#[tokio::test]
async fn subagent_threshold_uses_its_own_model_window_for_cap() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _percent = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.sampling_config.context_window = 256_000;
    let mut cfg = crate::agent::config::Config::default();
    cfg.session.auto_compact_max_tokens = Some(300_000);
    ctx.auto_compact_threshold_tiers = AutoCompactThresholdTiers::capture(&cfg);
    let threshold = ctx.resolve_auto_compact_threshold("child");
    let policy = resume_window::ResumeWindowPolicy::new(1_000_000, &threshold, ctx.parent_non_interactive);
    assert_eq!(policy.token_limit(), 300_000);
    assert!(!policy.fits(300_001));
    assert_eq!(policy.plan_force_compact(300_000, false), resume_window::ResumeForceCompact::Arm);
}

#[tokio::test]
async fn subagent_of_non_interactive_parent_gets_no_default_cap() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _percent = fuigo_test_support::EnvGuard::unset("FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT");
    let mut ctx = ctx_with_toggle(HashMap::new());
    ctx.parent_non_interactive = true;
    ctx.remote_settings = Some(crate::util::config::RemoteSettings {
        auto_compact_threshold_percent: Some(85),
        ..Default::default()
    });
    let threshold = ctx.resolve_auto_compact_threshold("child");
    let policy = resume_window::ResumeWindowPolicy::new(1_000_000, &threshold, ctx.parent_non_interactive);
    assert_eq!(policy.token_limit(), 850_000);
    assert_eq!(threshold.effective(1_000_000, false), 40);
}

/// A resumed child whose last call has no result (its process ended) is not told the user cancelled it, or that the tool
/// was not executed: nobody knows whether it ran.
#[allow(clippy::disallowed_methods, reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there")]
#[tokio::test]
async fn bootstrap_resume_reports_a_lost_call_as_process_ended() {
    use fuigo_sampling_types::conversation::{ConversationItem, ToolCall};
    let mut req = bootstrap_test_request(false);
    req.id = "child-boot-lost".into();
    req.resume_from = Some("child-boot-lost".into());
    let ctx = ctx_with_toggle(HashMap::new());
    let dir = tempfile::tempdir().expect("tempdir");
    let chat_file = dir.path().join(crate::session::storage::CHAT_HISTORY_FILE);
    let mut chat = String::new();
    for item in [
        ConversationItem::system("sys"),
        ConversationItem::user("first turn"),
        ConversationItem::assistant_tool_calls(vec![ToolCall {
            id: "call_LOST".into(),
            name: "bash".to_string(),
            arguments: "{}".into(),
        }]),
    ] {
        chat.push_str(&serde_json::to_string(&item).expect("serialize item"));
        chat.push('\n');
    }
    std::fs::write(&chat_file, &chat).expect("write chat history");
    let child = SessionInfo {
        id: acp::SessionId::new("child-boot-lost"),
        cwd: "/tmp".into(),
    };
    let source = ResumeSourceData {
        subagent_id: "child-boot-lost".into(),
        subagent_type: "general-purpose".into(),
        persona: None,
        model_id: Some("m".into()),
        child_cwd: "/tmp".into(),
        worktree_path: None,
        snapshot_ref: None,
        child_session_id: "child-boot-lost".into(),
        capability_mode: None,
    };
    let out = bootstrap_initial_context(
        &req,
        Some(&source),
        &ctx,
        &child,
        dir.path(),
        None,
        "m",
        false,
        super::resume_window::ResumeWindowPolicy {
            context_window: 128_000,
            auto_compact_threshold_percent: 85,
        },
    )
    .await;
    let BootstrapInitialContext::Ready(ic) = out else {
        panic!("a resume must not abort");
    };
    let Some(ConversationItem::ToolResult(result)) = ic.conversation.last() else {
        panic!("the lost call has a result: {:?}", ic.conversation);
    };
    assert_eq!(result.tool_call_id, "call_LOST");
    assert!(result.content.contains("may still be running"), "{}", result.content);
    assert!(!result.content.contains("was not executed"), "{}", result.content);
}
