use super::support::*;
use super::*;
use fuigo_test_support::sse::{
    responses_api_reasoning_then_tool_call_events, responses_api_script_exact,
};
use fuigo_test_support::{MockInferenceServer, ScriptedResponse};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// `SessionActor` turn futures overflow the default test thread stack.
pub(super) fn block_on_session(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(f)
        .expect("spawn large-stack test thread")
        .join()
        .expect("test thread");
}

pub(super) fn current_thread_local<F>(f: F)
where
    F: Future<Output = ()> + 'static,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    tokio::task::LocalSet::new().block_on(&rt, f);
}

pub(super) const TODO_ARGS: &str =
    r#"{"todos":[{"id":"t1","content":"poll","status":"completed"}]}"#;
/// A `search_replace` call: an edit, so a non-yolo permission manager always prompts for it.
const SEARCH_REPLACE_ARGS: &str =
    r#"{"file_path":"/tmp/permission-hook.txt","old_string":"a","new_string":"b"}"#;

fn capture_notifications(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    method: &'static str,
) -> std::rc::Rc<std::cell::RefCell<Vec<serde_json::Value>>> {
    let fired = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let sink = fired.clone();
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                    let _ = args.response_tx.send(Ok(()));
                }
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args)
                    if args.request.method.as_ref() == method =>
                {
                    sink.borrow_mut()
                        .push(serde_json::from_str(args.request.params.get()).unwrap());
                }
                _ => {}
            }
        }
    });
    fired
}

/// Answers **every** `PersistenceMsg` that carries a `respond_to`, so a driven turn can only fail
/// for the reason a test is actually injecting and never because "the persistence actor is gone".
///
/// `flush` decides what the turn-end fsync barrier (`FlushAndAck`) returns; that is the only fault
/// this stub can inject. The variants without a `respond_to` are fire-and-forget writes with no
/// caller waiting on them, so dropping those is not observable.
///
/// `ExecutionState` is the arm that has to do real work: a turn with `max_turns` set opens a
/// durable execution record before the first model call (`SessionActor::handle_turn_input`), reads
/// it once per sampling round and mutates it on every admission, so a stubbed `Ok` would make the
/// bounded-execution state machine meaningless. It is applied against a real temp dir, the same way
/// `execution_state::tests::fixture_actor` and the bounded-compaction fixture do.
pub(super) fn spawn_persistence_stub(
    rx: tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
    flush: fn() -> std::io::Result<()>,
) {
    spawn_persistence_stub_observing(rx, flush, |_| {});
}

/// [`spawn_persistence_stub`] that also shows every message to `observe` before serving it, for
/// a test that watches the write stream (`slash_authority_turn_tests` counts user-message
/// chunks) without having to keep a second, drifting copy of the responder table.
pub(super) fn spawn_persistence_stub_observing(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
    flush: fn() -> std::io::Result<()>,
    mut observe: impl FnMut(&PersistenceMsg) + 'static,
) {
    let execution_dir = tempfile::tempdir().expect("execution state dir");
    tokio::task::spawn_local(async move {
        // Held for the lifetime of the drain so the execution record outlives the turn.
        let execution_dir = execution_dir;
        while let Some(msg) = rx.recv().await {
            observe(&msg);
            match msg {
                PersistenceMsg::FlushAndAck { respond_to } => {
                    let _ = respond_to.send(flush());
                }
                PersistenceMsg::ExecutionState {
                    mutation,
                    respond_to,
                } => {
                    let _ = respond_to.send(
                        crate::session::execution_state::apply(execution_dir.path(), mutation)
                            .await,
                    );
                }
                PersistenceMsg::PresentationHints { respond_to, .. }
                | PersistenceMsg::ReplaceChatHistoryForStripAndAck { respond_to, .. }
                | PersistenceMsg::ReplaceChatHistoryAndAck { respond_to, .. }
                | PersistenceMsg::DeleteGoalModeState { respond_to }
                | PersistenceMsg::WorkflowRunStateAndAck { respond_to, .. }
                | PersistenceMsg::ProbeWritable { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                }
                PersistenceMsg::CommitCompactionAndAck { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                PersistenceMsg::AppendUpdateDurablyAndAck { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                PersistenceMsg::AppendCwdSwitchAndAck { respond_to, .. } => {
                    let _ = respond_to.send(Ok(fuigo_chat_state::StrictAppendAck::Appended));
                }
                PersistenceMsg::CopyFile { one_shot } => {
                    let _ = one_shot.send(Ok(crate::session::persistence::SessionStateCopy {
                        files: Vec::new(),
                    }));
                }
                // Fire-and-forget: no `respond_to`, so nothing is waiting on these.
                _ => {}
            }
        }
    });
}

/// Injects ENOSPC on the turn-end flush barrier, and only there.
fn drain_persistence_flush_enospc(rx: tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>) {
    spawn_persistence_stub(rx, || {
        Err(std::io::Error::from(std::io::ErrorKind::StorageFull))
    });
}

/// `session_id` must be unique per test. The turn loop does not use the execution record
/// `handle_turn_input` opened; it re-resolves it from the process-global registry with
/// `Execution::for_prompt(session_id, prompt_id)`, which is `CURRENT[session_id]` filtered by
/// prompt id, and `Execution::open` overwrites `CURRENT[session_id]`. `create_test_actor` hands
/// every test the same `test-actor`, so two of these actors alive on different test threads
/// would have the later `open` evict the earlier test's record: that test's loop then runs with
/// `execution = None` - no finalization trigger, no durable mirror, no admission - and a test
/// meant to fail on the broken product passes instead (`max_turns_bound_tests` did, 2 of 3 in
/// every run at `--test-threads=16`, until each actor got its own session id).
///
/// `permission_gateway` installs a non-yolo permission manager and the read+edit toolset, so a
/// scripted `search_replace` call prompts the client and the client's answer decides the turn.
pub(super) async fn actor_with_mock_sampler(
    server: &MockInferenceServer,
    session_id: &str,
    persistence_tx: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
    max_turns: Option<usize>,
    permission_gateway: Option<fuigo_acp_lib::AcpAgentGatewaySender>,
) -> Arc<SessionActor> {
    actor_with_mock_sampler_configured(
        server,
        session_id,
        persistence_tx,
        gateway_tx,
        max_turns,
        permission_gateway,
        |_| {},
    )
    .await
}

/// [`actor_with_mock_sampler`], with `configure` applied to the actor before it is shared.
pub(super) async fn actor_with_mock_sampler_configured(
    server: &MockInferenceServer,
    session_id: &str,
    persistence_tx: tokio::sync::mpsc::UnboundedSender<PersistenceMsg>,
    gateway_tx: tokio::sync::mpsc::UnboundedSender<fuigo_acp_lib::AcpClientMessage>,
    max_turns: Option<usize>,
    permission_gateway: Option<fuigo_acp_lib::AcpAgentGatewaySender>,
    configure: impl FnOnce(&mut SessionActor),
) -> Arc<SessionActor> {
    let sampling_cfg = fuigo_sampler::SamplerConfig {
        api_key: Some("test-key".to_string()),
        base_url: server.url(),
        model: "test".to_string(),
        api_backend: fuigo_sampler::ApiBackend::Responses,
        context_window: 256_000,
        max_retries: Some(0),
        idle_timeout_secs: Some(30),
        ..Default::default()
    };
    let (sampler_event_tx, sampler_event_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_sampler::SamplingEvent>();
    let sampler_handle = fuigo_sampler::SamplerActor::spawn(
        sampling_cfg,
        fuigo_sampler::RetryPolicy {
            max_retries: 0,
            rate_limit_retry_threshold: 0,
            ..Default::default()
        },
        sampler_event_tx,
    );

    let mut actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.session_info.id = acp::SessionId::new(session_id);
    actor.sampler_handle = sampler_handle;
    actor.max_turns = max_turns;
    configure(&mut actor);
    if let Some(gateway) = permission_gateway {
        *actor.agent.borrow_mut() = test_agent_with_tools(read_and_edit_toolset()).await;
        install_permission_manager(&mut actor, /* yolo */ false, gateway);
    } else {
        *actor.agent.borrow_mut() = test_fuigo_build_agent_with_todo().await;
    }

    let mut cfg = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("test actor has sampling config");
    cfg.base_url = server.url();
    cfg.api_backend = fuigo_sampling_types::ApiBackend::Responses;
    cfg.model = "test".to_string();
    actor.chat_state_handle.update_sampling_config(cfg);
    let mut creds = actor.chat_state_handle.get_credentials().await;
    creds.api_key = Some("test-key".to_string());
    actor.chat_state_handle.update_credentials(creds);

    actor
        .workspace_ops
        .bind_local_session(
            &actor.session_id_string(),
            actor.tool_context.cwd.as_path().to_path_buf(),
            actor.tool_context.hunk_tracker_handle.clone(),
            actor.agent.borrow().tool_bridge().toolset(),
            None,
            actor.tool_context.peer_influence.clone(),
        )
        .expect("bind_local_session");

    let actor = Arc::new(actor);
    {
        let drainer = actor.clone();
        let mut sampler_event_rx = sampler_event_rx;
        tokio::task::spawn_local(async move {
            while let Some(event) = sampler_event_rx.recv().await {
                drainer.handle_sampling_event(event).await;
            }
        });
    }
    actor
}

pub(super) async fn run_prompt(
    actor: &Arc<SessionActor>,
    prompt_id: &str,
) -> Result<crate::session::commands::PromptTurnOk, acp::Error> {
    let prompt_blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
        "hello".to_string(),
    ))];
    tokio::time::timeout(
        Duration::from_secs(60),
        actor.handle_prompt(
            prompt_id,
            prompt_blocks,
            PromptMode::Agent,
            None,
            None,
            None,
            None,
            true,
            /* send_now */ false,
            None,
            None,
            None,
        ),
    )
    .await
    .expect("turn must finish within timeout")
}

/// This is also the one test that drives a real turn into `StopFailure`.
/// Deleting the report in the turn's error arm leaves a host that watched the turn start waiting forever.
#[test]
fn completed_turn_flush_enospc_returns_error_and_reports_stop_failure() {
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start()
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                ScriptedResponse::sse(responses_api_script_exact("done", "test")),
            );

            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let fired = capture_notifications(gateway_rx, "fuigo/hooks/event");
            let (persistence_tx, persistence_rx) =
                tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            drain_persistence_flush_enospc(persistence_rx);

            let actor = actor_with_mock_sampler(
                &server,
                "disk-full-completed",
                persistence_tx,
                gateway_tx,
                None,
                None,
            )
            .await;
            let mut hooks = crate::extensions::hooks::ClientHooks::new();
            hooks.insert(
                fuigo_hooks::event::HookEventName::StopFailure,
                vec![crate::extensions::hooks::ClientHookGroup {
                    matcher: None,
                    callback_ids: vec!["cb".to_string()],
                    timeout: None,
                }],
            );
            *actor.client_hooks.borrow_mut() = hooks;
            let queue = super::turn_end_hooks::TurnEndQueue::spawn(actor.clone());

            let error = run_prompt(&actor, "disk-full-completed")
                .await
                .expect_err("completed turn must fail when flush hits ENOSPC");
            queue.drain().await;

            assert_eq!(error.message, "No space left on device");
            let fired = fired.borrow();
            assert_eq!(fired.len(), 1);
            assert_eq!(fired[0]["hookEventName"], "stop_failure");
        });
    });
}

/// Answers the tool-call permission prompt with `Cancelled`, which is what a user pressing Esc
/// on the prompt sends; the turn then ends `TurnOutcome::Cancelled`.
fn drain_gateway_cancelling_permission(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) {
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                    let _ = args.response_tx.send(Ok(()));
                }
                fuigo_acp_lib::AcpClientMessage::RequestPermission(args) => {
                    let _ = args
                        .response_tx
                        .send(Ok(acp::RequestPermissionResponse::new(
                            acp::RequestPermissionOutcome::Cancelled,
                        )));
                }
                _ => {}
            }
        }
    });
}

/// The turn-end flush barrier is the LAST thing a cancelled turn does, and it fails here with
/// ENOSPC. `handle_turn_input` may only rewrite a `Completed`/`StationarityEnded` outcome into a
/// disk-full error; a cancellation the user asked for must still come back as `Cancelled`, or the
/// host is told its Esc failed with a storage error it cannot act on.
///
/// The cancellation is a real one: the client answers the tool-call permission prompt with
/// `Cancelled`, which is what a user pressing Esc on that prompt sends, and the turn ends
/// `TurnOutcome::Cancelled`. It used to be driven by `max_turns = Some(0)`, which is not a
/// configuration the product can be in - `spawn.rs` refuses it with "max_turns must be greater
/// than 0" - and which under bounded execution failed the prompt outright instead of cancelling
/// it. The flag's own stop is a different outcome with a different completion kind
/// (`MaxTurnsReached`, reported to headless as `error_max_turns`); `max_turns_bound_tests` owns it.
#[test]
fn cancelled_turn_flush_enospc_still_reports_cancellation() {
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start()
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                ScriptedResponse::sse(responses_api_reasoning_then_tool_call_events(
                    "poll",
                    "disk-full-cancel-call",
                    "search_replace",
                    SEARCH_REPLACE_ARGS,
                    "test",
                )),
            );

            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let permission_gateway = fuigo_acp_lib::AcpAgentGatewaySender::new(gateway_tx.clone());
            drain_gateway_cancelling_permission(gateway_rx);
            let (persistence_tx, persistence_rx) =
                tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            drain_persistence_flush_enospc(persistence_rx);

            let actor = actor_with_mock_sampler(
                &server,
                "disk-full-cancelled",
                persistence_tx,
                gateway_tx,
                None,
                Some(permission_gateway),
            )
            .await;
            let ok = run_prompt(&actor, "disk-full-cancelled")
                .await
                .expect("a cancelled turn must not become a disk-full error");
            assert_eq!(ok.stop_reason, acp::StopReason::Cancelled);
        });
    });
}

#[test]
fn r402_one_prompt_compacts_three_tool_refills() {
    use fuigo_test_support::{InferenceEndpoint, InferenceRequestMatcher};
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start().await.unwrap();
            let endpoint = InferenceEndpoint::Responses;
            let work = InferenceRequestMatcher::foreground(endpoint);
            let side = InferenceRequestMatcher::auxiliary(endpoint);
            let summary =
                "The user requested a review. The previous tool round is complete. ".repeat(10);
            let mut summaries = Vec::new();
            for index in 0..3 {
                let arguments = serde_json::json!({"merge": false, "todos": [{
                    "id": index.to_string(), "content": "large task ".repeat(500), "status": "completed"
                }]});
                let name = format!("refill-{index}");
                let events = responses_api_reasoning_then_tool_call_events(
                    "Track progress",
                    &name,
                    "todo_write",
                    &arguments.to_string(),
                    "test",
                );
                let _refill = server.expect_response(name, work, ScriptedResponse::sse(events));
                let overflow = serde_json::json!({"error": {
                    "message": "This model's maximum context length was exceeded",
                    "type": "invalid_request_error",
                    "code": "context_length_exceeded"
                }});
                let _overflow = server.expect_response(
                    format!("provider overflow {index}"),
                    work,
                    ScriptedResponse::json(400, overflow),
                );
                let response = ScriptedResponse::sse(responses_api_script_exact(&summary, "test"));
                summaries.push(server.expect_response(
                    format!("compaction {index}"),
                    side,
                    response,
                ));
            }
            let last = server.expect_response(
                "completed prompt",
                work,
                ScriptedResponse::sse(responses_api_script_exact("done", "test")),
            );
            let (gateway, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            drain_gateway(gateway_rx);
            let (persistence, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            let commits = std::rc::Rc::new(std::cell::Cell::new(0));
            let observed = commits.clone();
            let observe = move |message: &PersistenceMsg| {
                if matches!(message, PersistenceMsg::CommitCompactionAndAck { .. }) {
                    observed.set(observed.get() + 1);
                }
            };
            spawn_persistence_stub_observing(persistence_rx, || Ok(()), observe);
            let actor =
                actor_with_mock_sampler(&server, "refills", persistence, gateway, None, None).await;
            actor
                .chat_state_handle
                .replace_conversation(vec![ConversationItem::system(
                    "Help the user review their files.",
                )]);
            run_prompt(&actor, "three-refills").await.unwrap();
            assert_eq!(commits.get(), 3, "{}", server.request_log_summary());
            last.assert_satisfied();
            for summary in &summaries {
                summary.assert_satisfied();
            }
        });
    });
}

#[derive(Clone, Copy)]
enum SummaryOutcome {
    Complete,
    Fail,
    Stop,
}

#[test]
fn goal_send_now_reaches_first_request_after_compaction() {
    send_during_compaction(SummaryOutcome::Complete);
}

#[test]
fn goal_send_now_reaches_first_request_after_compaction_failure() {
    send_during_compaction(SummaryOutcome::Fail);
}

#[test]
fn stop_during_compaction_holds_unsent_goal_messages() {
    send_during_compaction(SummaryOutcome::Stop);
}

fn send_during_compaction(outcome: SummaryOutcome) {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _home = fuigo_test_support::FuigoHome::new();
    block_on_session(move || {
        current_thread_local(async move {
            tokio::time::timeout(Duration::from_secs(60), drive_compaction(outcome))
                .await
                .expect("compaction and the next request or Stop must settle");
        });
    });
}

async fn drive_compaction(outcome: SummaryOutcome) {
    use fuigo_test_support::{InferenceEndpoint, InferenceRequestMatcher};

    let server = MockInferenceServer::start().await.unwrap();
    let endpoint = InferenceEndpoint::Responses;
    let response = match outcome {
        SummaryOutcome::Fail => ScriptedResponse::text(400, "invalid summary request"),
        SummaryOutcome::Complete | SummaryOutcome::Stop => {
            let summary = "Earlier work is complete. ".repeat(30);
            let mut events = responses_api_script_exact(&summary, "test");
            // Block before response.completed because the sampler can skip the trailing sentinel.
            events.pop();
            ScriptedResponse::sse(events)
        }
    };
    let mut summary = server.expect_response_blocked(
        "summary",
        InferenceRequestMatcher::auxiliary(endpoint),
        response,
    );
    let mut next = server.expect_response_blocked(
        "first answer",
        InferenceRequestMatcher::foreground(endpoint),
        ScriptedResponse::sse(responses_api_script_exact("done", "test")),
    );
    let (gateway, gateway_rx) = mpsc::unbounded_channel();
    let queues = capture_notifications(
        gateway_rx,
        crate::session::prompt_queue::QUEUE_CHANGED_METHOD,
    );
    let (persistence, persistence_rx) = mpsc::unbounded_channel();
    let committed = std::rc::Rc::new(std::cell::Cell::new(false));
    let observed = committed.clone();
    spawn_persistence_stub_observing(
        persistence_rx,
        || Ok(()),
        move |message| {
            if matches!(message, PersistenceMsg::CommitCompactionAndAck { .. }) {
                observed.set(true);
            }
        },
    );
    let (events, event_rx) = mpsc::unbounded_channel();
    let actor = actor_with_mock_sampler_configured(
        &server,
        "goal-compaction",
        persistence,
        gateway,
        None,
        None,
        |actor| actor.event_tx = events,
    )
    .await;
    actor.chat_state_handle.replace_conversation(vec![
        ConversationItem::system("Help with the task."),
        ConversationItem::user("Start the task."),
        ConversationItem::assistant("Earlier progress. ".repeat(2000)),
    ]);
    actor
        .compaction
        .force_compact
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (cmd, cmd_rx) = mpsc::unbounded_channel();
    let (_chat, chat_rx) = mpsc::unbounded_channel();
    tokio::task::spawn_local(run_session(
        actor.clone(),
        cmd_rx,
        chat_rx,
        event_rx,
        None,
        Arc::new(Mutex::new(
            fuigo_workspace::file_system::CodebaseIndexManager::new(),
        )),
        actor.session_info.cwd_path(),
        fs_watch::FsWatchCapabilities::none(),
    ));
    let send = |id: &str, send_now| {
        let (respond_to, reply) = oneshot::channel();
        let mut prompt_blocks = super::prompt_gate_tests::text_prompt(id);
        if matches!(outcome, SummaryOutcome::Stop) && send_now {
            prompt_blocks.push(acp::ContentBlock::Image(acp::ImageContent::new(
                "AAAA",
                "image/png",
            )));
        }
        cmd.send(SessionCommand::Prompt {
            prompt_id: id.into(),
            prompt_blocks,
            prompt_mode: PromptMode::Agent,
            artifact_upload_ctx: None,
            client_identifier: Some("owner".into()),
            screen_mode: None,
            verbatim: false,
            traceparent: None,
            json_schema: None,
            send_now,
            admission: None,
            origin: crate::session::PromptOrigin::User,
            peer_terminal: None,
            tool_overrides_update: None,
            respond_to,
            prompt_admitted: None,
            persist_ack: None,
            parsed_prompt_tx: None,
        })
        .unwrap();
        reply
    };
    let _running = send("continue", false);
    summary.wait_blocked().await;
    set_goal_harness_for_tests(&actor);
    actor.goal_tracker.lock().create_goal(
        "goal".into(),
        "Finish the task".into(),
        None,
        0,
        "2026-01-01T00:00:00Z".into(),
        None,
    );
    let queued = send("old wording", false);
    let direct = send("first correction", true);
    cmd.send(SessionCommand::InterjectQueuedPrompt {
        id: "old wording".into(),
        expected_version: 0,
        owner: Some("owner".into()),
        new_text: Some("second correction".into()),
    })
    .unwrap();
    let flush_actor = || async {
        let (respond_to, flushed) = oneshot::channel();
        cmd.send(SessionCommand::FlushComplete { respond_to })
            .unwrap();
        flushed.await.unwrap().unwrap();
    };
    flush_actor().await;
    assert_eq!(actor.pending_interjections.len(), 2);
    let before = server.request_bodies().len();
    if matches!(outcome, SummaryOutcome::Stop) {
        let stop = crate::session::CancelOptions {
            cancel_subagents: true,
            trigger: Some(crate::session::CancelTrigger::CtrlC),
            user_initiated: true,
            ..Default::default()
        };
        cmd.send(SessionCommand::Cancel(stop.clone())).unwrap();
        cmd.send(SessionCommand::Cancel(stop)).unwrap();
        flush_actor().await;
        for mut reply in [direct, queued] {
            let reply = reply
                .try_recv()
                .expect("Stop settles the original request")
                .unwrap();
            assert_eq!(reply.stop_reason, acp::StopReason::Cancelled);
            assert!(matches!(
                reply.completion_kind,
                PromptCompletionKind::Cancelled { context: Some(ctx), .. }
                    if ctx.reason.as_deref() == Some("stopped_prompt")
            ));
        }
        summary.release();
        let state = actor.state.lock().await;
        assert!(state.running_task.is_none());
        let rows = actor.build_queue_wire(&state);
        assert_eq!(
            rows.iter().map(|row| row.text.as_str()).collect::<Vec<_>>(),
            ["first correction", "second correction"]
        );
        assert_eq!(rows[0].id, "first correction");
        assert!(matches!(
            state.pending_inputs[0].prompt_blocks.last(),
            Some(acp::ContentBlock::Image(image)) if image.data == "AAAA"
        ));
        assert!(rows.iter().all(|row| row.owner.as_deref() == Some("owner")));
        assert!(rows.iter().all(|row| row.kind == "stopped_prompt"));
        assert!(
            state
                .pending_inputs
                .iter()
                .all(InputItem::is_queue_editable)
        );
        drop(state);
        let visible = serde_json::to_value(&rows).unwrap();
        while !queues.borrow().iter().any(|q| q["entries"] == visible) {
            tokio::task::yield_now().await;
        }
        assert_eq!(server.request_bodies().len(), before);
        cmd.send(SessionCommand::InterjectQueuedPrompt {
            id: rows[0].id.clone(),
            expected_version: rows[0].version,
            owner: rows[0].owner.clone(),
            new_text: None,
        })
        .unwrap();
        next.wait_received().await;
        let input = server.request_bodies()[before]["input"].to_string();
        assert!(input.contains("first correction"));
        next.release();
        return;
    }
    summary.release();
    next.wait_received().await;
    for reply in [direct, queued] {
        assert!(matches!(
            reply.await.unwrap().unwrap().completion_kind,
            PromptCompletionKind::RemovedFromQueue
        ));
    }
    assert_eq!(committed.get(), matches!(outcome, SummaryOutcome::Complete));
    let input = server.request_bodies()[before]["input"].to_string();
    assert_eq!(input.matches("first correction").count(), 1);
    assert_eq!(input.matches("second correction").count(), 1);
    assert!(input.find("first correction") < input.find("second correction"));
    assert!(!input.contains("old wording"));
    next.release();
}
