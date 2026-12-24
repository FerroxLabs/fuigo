//! Resume re-park of the `exit_plan_mode` approval and the mid-turn disconnect handling.
//!
//! On resume the shell re-issues the `fuigo/exit_plan_mode` reverse-request when `awaiting_plan_approval` was persisted.
//! That recreates a live waiter, so the pager's existing approve/revise/abandon path works unchanged.
//! These tests pin the reverse-request shape, when the awaiting bit is set and cleared, and the mid-turn disconnect path.
//! A graceful client disconnect must NOT auto-approve.

use super::support::*;
use super::*;

/// Build the typed approval response the pager would send back. `"revised"` is the user's revise with no feedback;
/// a bare `"cancelled"` is what a client sends on its own (turn end, dismissal), old clients included.
fn ext_response(outcome: &str) -> Arc<serde_json::value::RawValue> {
    let body = match outcome {
        "revised" => serde_json::json!({ "outcome": "cancelled", "revise": true }),
        other => serde_json::json!({ "outcome": other }),
    };
    serde_json::value::to_raw_value(&body).unwrap().into()
}

/// Actor with both gateway and persistence receivers retained (the shared `build_actor` drops persistence).
async fn actor_with_channels() -> (
    std::sync::Arc<SessionActor>,
    tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
) {
    let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    let (actor, _ev) = create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
    (std::sync::Arc::new(actor), gateway_rx, persistence_rx)
}

/// Latest persisted `awaiting_plan_approval` value, or `None` if plan-mode state was never persisted.
fn last_persisted_awaiting(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>,
) -> Option<bool> {
    let mut last = None;
    while let Ok(msg) = rx.try_recv() {
        if let PersistenceMsg::PlanModeState(snapshot) = msg {
            last = Some(snapshot.awaiting_plan_approval);
        }
    }
    last
}

#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_issues_reverse_request_and_clears_flag() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            // Stand in for the pager: answer the exit_plan_mode reverse-request with "approved"; ack the fire-and-forget pending broadcasts
            let responder = tokio::task::spawn_local(async move {
                let mut seen_method = None;
                let mut seen_session = None;
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            seen_method = Some(args.request.method.to_string());
                            let req: serde_json::Value =
                                serde_json::from_str(args.request.params.get()).unwrap();
                            seen_session = req
                                .get("sessionId")
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            let _ = args
                                .response_tx
                                .send(Ok(acp::ExtResponse::new(ext_response("approved"))));
                            break;
                        }
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
                (seen_method, seen_session)
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-resume"));
            let parsed = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await
                .expect("approval round-trip should succeed");

            assert_eq!(parsed.outcome, "approved");
            assert!(
                !actor.plan_mode.lock().is_awaiting_plan_approval(),
                "awaiting flag must clear once the approval is answered"
            );

            let (method, session_id) = responder.await.unwrap();
            assert_eq!(method.as_deref(), Some("fuigo/exit_plan_mode"));
            assert_eq!(
                session_id.as_deref(),
                Some(actor.session_info.id.0.as_ref()),
                "reverse-request must carry a non-empty sessionId (design §5.4)"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_clears_flag_on_request_changes() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            let _ = args
                                .response_tx
                                .send(Ok(acp::ExtResponse::new(ext_response("cancelled"))));
                            break;
                        }
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-resume-revise"));
            let parsed = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await
                .expect("approval round-trip should succeed");

            assert_eq!(parsed.outcome, "cancelled");
            // Request-changes leaves plan mode active but never strands the bit.
            assert!(!actor.plan_mode.lock().is_awaiting_plan_approval());
            responder.await.unwrap();
        })
        .await;
}

/// An unparseable approval response must fail CLOSED to `"cancelled"` (stay in plan mode), never fall open to `"approved"`.
#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_parse_fallback_fails_closed() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            // Garbage payload that does not deserialize to ExitPlanModeExtResponse.
                            let garbage: Arc<serde_json::value::RawValue> =
                                serde_json::value::to_raw_value(&serde_json::json!(
                                    "not-an-object"
                                ))
                                .unwrap()
                                .into();
                            let _ = args.response_tx.send(Ok(acp::ExtResponse::new(garbage)));
                            break;
                        }
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-garbage"));
            let parsed = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await
                .expect("round-trip returns Ok even for a garbage payload");
            assert_eq!(parsed.outcome, "cancelled");
            responder.await.unwrap();
        })
        .await;
}

/// REAL park (not seeded): drive a genuine `exit_plan_mode` call through `prepare_tool_call` and simulate a client disconnect mid-approval.
/// The tool must NOT auto-execute and plan mode stays Active.
/// `awaiting_plan_approval=true` is PERSISTED (what would land in `plan_mode.json`) so a fresh resume re-parks.
#[tokio::test(flavor = "current_thread")]
async fn real_exit_plan_mode_disconnect_keeps_awaiting_persisted() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx, mut persistence_rx) = actor_with_channels().await;
            // Real enter/exit_plan_mode tools so prepare_tool_call parses a genuine call.
            *actor.agent.borrow_mut() = test_agent_with_plan_tools().await;
            // Plan mode Active with a real plan.md at the tracker path.
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("plan.md"), "# Plan\n- step 1\n").unwrap();
            {
                let mut tracker = actor.plan_mode.lock();
                *tracker =
                    crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                tracker.activate_from_tool();
            }

            // Pager receives the gate then disconnects (drops the request).
            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            drop(args); // No response, so the waiter sees "unable to receive response"
                            break;
                        }
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let call = crate::sampling::types::ToolCallResponse {
                id: "call-exit".to_string(),
                kind: "function".to_string(),
                function: crate::sampling::types::ToolCallFunction::new("exit_plan_mode", "{}"),
            };
            let mut deferred = Vec::new();
            let outcome = actor
                .prepare_tool_call(call, &mut deferred)
                .await
                .expect("prepare_tool_call should not error");

            // Disconnect must NOT auto-approve: the tool is not prepared/executed.
            match outcome {
                Err(ToolLoop::Cancelled) => {}
                other => panic!("expected ToolLoop::Cancelled on disconnect, got {other:?}"),
            }
            assert!(
                actor.plan_mode.lock().is_active(),
                "plan mode must remain Active after a disconnect (no auto-approve)"
            );
            assert!(
                actor.plan_mode.lock().is_awaiting_plan_approval(),
                "awaiting flag must remain set after a disconnect"
            );
            assert_eq!(
                last_persisted_awaiting(&mut persistence_rx),
                Some(true),
                "plan_mode.json must persist awaiting_plan_approval=true after disconnect"
            );
            responder.await.unwrap();
        })
        .await;
}

/// Headless, no UI client wired: the reverse-request can't be delivered, so `exit_plan_mode` falls through and executes (original behavior).
/// The proof is `prepare_tool_call` returning a prepared call rather than Cancelled.
#[tokio::test(flavor = "current_thread")]
async fn real_exit_plan_mode_no_client_executes_tool() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, gateway_rx, _persistence_rx) = actor_with_channels().await;
            // Drop the gateway receiver: the reverse-request enqueue fails ("unable to send"), the headless branch
            drop(gateway_rx);
            *actor.agent.borrow_mut() = test_agent_with_plan_tools().await;
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("plan.md"), "# Plan\n- step 1\n").unwrap();
            {
                let mut tracker = actor.plan_mode.lock();
                *tracker =
                    crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                tracker.activate_from_tool();
            }

            let call = crate::sampling::types::ToolCallResponse {
                id: "call-exit-headless".to_string(),
                kind: "function".to_string(),
                function: crate::sampling::types::ToolCallFunction::new("exit_plan_mode", "{}"),
            };
            let mut deferred = Vec::new();
            let outcome = actor
                .prepare_tool_call(call, &mut deferred)
                .await
                .expect("prepare_tool_call should not error");
            // Headless: the tool is prepared (it will execute and exit plan mode).
            assert!(
                outcome.is_ok(),
                "headless exit_plan_mode should fall through to execute the tool"
            );
        })
        .await;
}

/// Quitting while the approval is parked (a disconnect) keeps `awaiting_plan_approval` set so the next resume re-parks the gate.
/// Not seeded: `request_plan_approval` sets the bit itself.
#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_keeps_flag_when_client_disconnects() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx, mut persistence_rx) = actor_with_channels().await;

            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            drop(args); // No response, so ext_method sees Err
                            break;
                        }
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-resume-quit"));
            let result = actor
                .request_plan_approval(&tool_call_id, Some("# Plan".into()))
                .await;

            assert!(result.is_err(), "disconnect should surface as an error");
            assert!(
                actor.plan_mode.lock().is_awaiting_plan_approval(),
                "awaiting flag must survive a client disconnect"
            );
            assert_eq!(
                last_persisted_awaiting(&mut persistence_rx),
                Some(true),
                "the parked approval must be persisted as awaiting=true"
            );
            responder.await.unwrap();
        })
        .await;
}

/// Dropping the `request_plan_approval` future mid-await (the turn-cancel path) must clear the awaiting bit via `AwaitingApprovalGuard`.
#[tokio::test(flavor = "current_thread")]
async fn request_plan_approval_future_drop_clears_flag() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx) = build_actor().await;

            // Pager receives the request but never answers (keeps the parked await pending) so we can drop the future while it is in flight
            let responder = tokio::task::spawn_local(async move {
                while let Some(msg) = gateway_rx.recv().await {
                    match msg {
                        fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                            // Hold the response sender open: never resolve.
                            std::mem::forget(args);
                            break;
                        }
                        fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                            let _ = args.response_tx.send(Ok(()));
                        }
                        _ => {}
                    }
                }
            });

            let tool_call_id = acp::ToolCallId::new(Arc::from("tc-drop"));
            let mut fut =
                Box::pin(actor.request_plan_approval(&tool_call_id, Some("# Plan".into())));
            // Poll until the request is parked (awaiting flag set), then drop.
            tokio::select! {
                _ = &mut fut => panic!("request should still be parked (no answer)"),
                _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
            }
            assert!(actor.plan_mode.lock().is_awaiting_plan_approval());
            drop(fut); // Turn cancelled, so the guard runs

            assert!(
                !actor.plan_mode.lock().is_awaiting_plan_approval(),
                "dropping the parked future must clear the awaiting bit"
            );
            responder.abort();
        })
        .await;
}

/// Resume with the flag set but no `plan.md` on disk: clear the bit and issue NO reverse-request.
#[tokio::test(flavor = "current_thread")]
async fn resume_no_plan_md_clears_flag_without_request() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx, _persistence_rx) = actor_with_channels().await;
            // Point the tracker at an empty dir (no plan.md) and set the flag
            let dir = tempfile::tempdir().unwrap();
            {
                let mut tracker = actor.plan_mode.lock();
                *tracker =
                    crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                tracker.activate_from_tool();
                tracker.set_awaiting_plan_approval(true);
            }

            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            actor.clone().resume_plan_approval(completion_tx).await;

            assert!(
                !actor.plan_mode.lock().is_awaiting_plan_approval(),
                "missing plan.md must clear the stuck awaiting bit"
            );
            assert_eq!(
                update_kinds(&mut gateway_rx),
                ["plan_review_ended"],
                "no reverse-request when plan.md is missing; the clients are told the review is over"
            );
        })
        .await;
}

/// A restore that finds the bit already cleared (the review settled in between) sends no request and tells the clients
/// the review is over, so a client that held its queue for it lets go.
#[tokio::test(flavor = "current_thread")]
async fn resume_without_the_awaiting_bit_announces_the_end_of_the_review() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, mut gateway_rx, _persistence_rx) = actor_with_channels().await;
            assert!(!actor.plan_mode.lock().is_awaiting_plan_approval());
            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            actor.clone().resume_plan_approval(completion_tx).await;
            assert_eq!(update_kinds(&mut gateway_rx), ["plan_review_ended"]);
        })
        .await;
}

/// The `sessionUpdate` kinds of the fire-and-forget notifications sent so far; panics on any request.
fn update_kinds(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> Vec<String> {
    let mut kinds = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        let fuigo_acp_lib::AcpClientMessage::ExtNotification(args) = msg else {
            panic!("only notifications expected");
        };
        let params: serde_json::Value = serde_json::from_str(args.request.params.get()).unwrap();
        kinds.push(
            params["update"]["sessionUpdate"]
                .as_str()
                .unwrap_or("?")
                .to_owned(),
        );
    }
    kinds
}

/// Only a restored review that ends with no turn (abandon) tells the clients `plan_review_ended`; approve and revise start
/// a turn instead, whose end lets the clients send their queued prompts.
#[tokio::test(flavor = "current_thread")]
async fn resume_announces_the_end_of_a_review_only_when_no_turn_follows() {
    for (outcome, ends) in [
        ("abandoned", true),
        ("approved", false),
        ("revised", false),
        // R-451: an automatic cancel starts no turn, so the clients are told.
        ("cancelled", true),
    ] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (actor, gateway_rx, _persistence_rx) = actor_with_channels().await;
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("plan.md"), "# Plan\n").unwrap();
                {
                    let mut tracker = actor.plan_mode.lock();
                    *tracker =
                        crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                    tracker.activate_from_tool();
                    tracker.set_awaiting_plan_approval(true);
                }
                let kinds = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
                let seen = kinds.clone();
                let responder = tokio::task::spawn_local(async move {
                    let mut gateway_rx = gateway_rx;
                    while let Some(msg) = gateway_rx.recv().await {
                        match msg {
                            fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                                let _ = args
                                    .response_tx
                                    .send(Ok(acp::ExtResponse::new(ext_response(outcome))));
                            }
                            fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                                let params: serde_json::Value =
                                    serde_json::from_str(args.request.params.get()).unwrap();
                                if let Some(kind) = params["update"]["sessionUpdate"].as_str() {
                                    seen.borrow_mut().push(kind.to_owned());
                                }
                            }
                            _ => {}
                        }
                    }
                });
                let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
                actor.clone().resume_plan_approval(completion_tx).await;
                tokio::task::yield_now().await;
                let ended = kinds
                    .borrow()
                    .iter()
                    .filter(|k| *k == "plan_review_ended")
                    .count();
                assert_eq!(ended, usize::from(ends), "{outcome}: {:?}", kinds.borrow());
                assert!(
                    kinds.borrow().iter().any(|k| k == "interaction_resolved"),
                    "{outcome}"
                );
                responder.abort();
            })
            .await;
    }
}

/// The prompt id of the turn the actor is running, if any.
async fn running_id(actor: &SessionActor) -> Option<String> {
    actor
        .state
        .lock()
        .await
        .running_prompt_id()
        .map(str::to_owned)
}

/// Queue a row the way every turn source does (`pending_inputs`); its origin comes from the id prefix.
async fn queue_row(actor: &SessionActor, prompt_id: &str) {
    let (respond_to, _rx) = tokio::sync::oneshot::channel();
    let _ = actor
        .queue_input(queue_input_request(
            vec![acp::ContentBlock::Text(acp::TextContent::new("row"))],
            prompt_id,
            respond_to,
        ))
        .await;
}

/// Root cause of NOTES 1 to 3: every turn source (a client's prompt from any pane, phone or headless, a scheduled fire, a
/// task, subagent or workflow wake, the notification drain, a goal turn, a parent or peer message) queues into
/// `pending_inputs`, and `maybe_start_running_task` is the only place a queued turn starts. While a restore of a plan
/// review holds it, none of them starts; released, the queue runs.
#[tokio::test(flavor = "current_thread")]
async fn a_restoring_plan_review_holds_every_turn_source() {
    for source in [
        "user-row",
        "scheduler-fired-tkt",
        "task-completed-t1",
        "subagent-completed-s1",
        "workflow-completed-run-1",
        "notifications-1",
        "goal-summary-1",
        "parent-message-m1",
        "peer-message-m1",
        "peer-notice-m1",
    ] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (actor, _gateway_rx, _persistence_rx) = actor_with_channels().await;
                let hold = super::tool_calls::PlanRestoreHold::new(actor.clone());
                queue_row(&actor, source).await;
                let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
                SessionActor::maybe_start_running_task(actor.clone(), completion_tx.clone()).await;
                assert_eq!(
                    running_id(&actor).await,
                    None,
                    "{source} started during the restore"
                );
                assert_eq!(
                    actor
                        .state
                        .lock()
                        .await
                        .pending_inputs
                        .front()
                        .map(|i| i.prompt_id.clone()),
                    Some(source.to_owned()),
                    "{source}: the held row must stay queued"
                );
                drop(hold);
                assert_eq!(actor.plan_restore_holds.get(), 0);
                if source == "user-row" {
                    SessionActor::maybe_start_running_task(actor.clone(), completion_tx).await;
                    assert_eq!(
                        running_id(&actor).await.as_deref(),
                        Some(source),
                        "released"
                    );
                }
            })
            .await;
    }
}

/// Every exit of a restore releases its hold and starts what the queue holds: a user row queued during the review starts
/// at once when no turn follows, and only after the plan turn when approve or revise starts one. Clients holding for the
/// restore are told `plan_review_ended` exactly when no `plan-resume-*` turn and no live review will end their hold:
/// not awaiting, no plan.md, a failed request, abandon, and an "already pending" review a running turn asked for (NOTE 3).
/// An "already pending" restored review (its own resolution ends the clients' hold) and a dropped restore task send none.
#[tokio::test(flavor = "current_thread")]
async fn every_exit_of_a_restore_releases_the_queue() {
    for case in [
        "not awaiting",
        "no plan.md",
        "pending restored",
        "pending in a turn",
        "request failed",
        "request dropped",
        "abandoned",
        "approved",
        "revised",
        "auto cancelled",
        "dropped",
    ] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (actor, gateway_rx, _persistence_rx) = actor_with_channels().await;
                let dir = tempfile::tempdir().unwrap();
                if case != "no plan.md" {
                    std::fs::write(dir.path().join("plan.md"), "# Plan\n").unwrap();
                }
                if case != "not awaiting" {
                    let mut tracker = actor.plan_mode.lock();
                    *tracker =
                        crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                    tracker.activate_from_tool();
                    tracker.set_awaiting_plan_approval(true);
                }
                let resume_id =
                    crate::session::plan_resume_tool_call_id(actor.session_info.id.0.as_ref());
                let first_restore = match case {
                    "pending restored" | "pending in a turn" => {
                        let id = if case == "pending restored" {
                            resume_id.clone()
                        } else {
                            "call-plan".to_owned()
                        };
                        actor.pending_interactions.lock().unwrap().insert(
                            id,
                            (
                                crate::session::pending_interaction::PendingKind::PlanApproval,
                                None,
                            ),
                        );
                        // The earlier restore (or the running turn) that owns that review.
                        Some(super::tool_calls::PlanRestoreHold::new(actor.clone()))
                    }
                    _ => None,
                };
                let kinds = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
                let seen = kinds.clone();
                let answer = match case {
                    "abandoned" | "approved" | "revised" => Some(case),
                    "auto cancelled" => Some("cancelled"),
                    _ => None,
                };
                let responder = tokio::task::spawn_local(async move {
                    let mut gateway_rx = gateway_rx;
                    while let Some(msg) = gateway_rx.recv().await {
                        match msg {
                            fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => match answer {
                                Some(outcome) => {
                                    let _ = args
                                        .response_tx
                                        .send(Ok(acp::ExtResponse::new(ext_response(outcome))));
                                }
                                None if case == "request failed" => {
                                    let _ =
                                        args.response_tx.send(Err(acp::Error::internal_error()));
                                }
                                // The client let the review go without an answer (its view or tab dropped, or it went
                                // away): the waiter fails, so no restore outlives a review nobody holds (NOTE 3).
                                None if case == "request dropped" => drop(args),
                                None => std::mem::forget(args),
                            },
                            fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                                let params: serde_json::Value =
                                    serde_json::from_str(args.request.params.get()).unwrap();
                                if let Some(kind) = params["update"]["sessionUpdate"].as_str() {
                                    seen.borrow_mut().push(kind.to_owned());
                                }
                            }
                            fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                                let _ = args.response_tx.send(Ok(()));
                            }
                            _ => {}
                        }
                    }
                });
                queue_row(&actor, "user-row").await;
                let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
                let hold = super::tool_calls::PlanRestoreHold::new(actor.clone());
                if case == "dropped" {
                    let mut fut = Box::pin(
                        actor
                            .clone()
                            .resume_plan_approval_held(completion_tx.clone(), hold),
                    );
                    tokio::select! {
                        _ = &mut fut => panic!("the review is still open"),
                        _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                    }
                    assert_eq!(
                        actor.plan_restore_holds.get(),
                        1,
                        "{case}: held while the review is open"
                    );
                    assert_eq!(
                        running_id(&actor).await,
                        None,
                        "{case}: started during the review"
                    );
                    drop(fut);
                } else {
                    actor
                        .clone()
                        .resume_plan_approval_held(completion_tx.clone(), hold)
                        .await;
                }
                if case == "auto cancelled" {
                    // R-451: no paid revise; the review stays owed, so the next load re-parks it. Checked before the
                    // queued row's turn task runs: that row is an Agent-mode user prompt, and its turn leaves plan mode.
                    assert!(
                        actor.plan_mode.lock().is_awaiting_plan_approval(),
                        "{case}: the review must stay owed"
                    );
                }
                // Read before yielding: the started turn's task has not run yet.
                let started = running_id(&actor).await;
                tokio::task::yield_now().await;
                let ended = kinds
                    .borrow()
                    .iter()
                    .filter(|k| *k == "plan_review_ended")
                    .count();
                let want_cue = matches!(
                    case,
                    "not awaiting"
                        | "no plan.md"
                        | "pending in a turn"
                        | "request failed"
                        | "request dropped"
                        | "abandoned"
                        | "auto cancelled"
                );
                assert_eq!(ended, usize::from(want_cue), "{case}: {:?}", kinds.borrow());
                if let Some(first) = first_restore {
                    assert_eq!(
                        actor.plan_restore_holds.get(),
                        1,
                        "{case}: the first restore still holds"
                    );
                    assert_eq!(started, None, "{case}: started while the review is open");
                    drop(first);
                }
                assert_eq!(
                    actor.plan_restore_holds.get(),
                    0,
                    "{case}: a hold nothing clears"
                );
                // The restore itself starts the queue; only a review still open elsewhere (its own restore releases it
                // later) or a dropped restore (the session is going away) leaves that to the next start.
                let running =
                    if matches!(case, "pending restored" | "pending in a turn" | "dropped") {
                        SessionActor::maybe_start_running_task(
                            actor.clone(),
                            completion_tx.clone(),
                        )
                        .await;
                        running_id(&actor).await
                    } else {
                        started
                    };
                let running = running.unwrap_or_default();
                if matches!(case, "approved" | "revised") {
                    assert!(
                        running.starts_with("plan-resume-"),
                        "{case}: {running} ran ahead of the plan turn"
                    );
                    let queued: Vec<String> = actor
                        .state
                        .lock()
                        .await
                        .pending_inputs
                        .iter()
                        .map(|i| i.prompt_id.clone())
                        .collect();
                    assert_eq!(
                        queued.last().map(String::as_str),
                        Some("user-row"),
                        "{case}: {queued:?}"
                    );
                } else {
                    assert_eq!(running, "user-row", "{case}");
                }
                responder.abort();
            })
            .await;
    }
}

/// R-451 (1): a cancel the client sends on its own when a turn ends (`send_stale_cancel`) or a dismissal, which old
/// clients send too, never starts a paid revise of a restored review: no `plan-resume-*` turn is queued, the review
/// stays owed (the next load re-parks it) and the queue runs. Only the user's revise does (feedback or the mark).
#[tokio::test(flavor = "current_thread")]
async fn an_automatic_cancel_of_a_restored_review_starts_no_revise_turn() {
    for (answer, revises) in [
        (serde_json::json!({ "outcome": "cancelled" }), false),
        (
            serde_json::json!({ "outcome": "cancelled", "feedback": "  " }),
            false,
        ),
        (serde_json::json!({ "outcome": "something new" }), false),
        (
            serde_json::json!({ "outcome": "cancelled", "revise": true }),
            true,
        ),
        (
            serde_json::json!({ "outcome": "cancelled", "feedback": "smaller" }),
            true,
        ),
    ] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (actor, gateway_rx, _persistence_rx) = actor_with_channels().await;
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("plan.md"), "# Plan\n").unwrap();
                {
                    let mut tracker = actor.plan_mode.lock();
                    *tracker =
                        crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                    tracker.activate_from_tool();
                    tracker.set_awaiting_plan_approval(true);
                }
                let body: Arc<serde_json::value::RawValue> =
                    serde_json::value::to_raw_value(&answer).unwrap().into();
                let responder = tokio::task::spawn_local(async move {
                    let mut gateway_rx = gateway_rx;
                    while let Some(msg) = gateway_rx.recv().await {
                        match msg {
                            fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                                let _ = args
                                    .response_tx
                                    .send(Ok(acp::ExtResponse::new(body.clone())));
                            }
                            fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                                let _ = args.response_tx.send(Ok(()));
                            }
                            _ => {}
                        }
                    }
                });
                let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
                actor.clone().resume_plan_approval(completion_tx).await;
                let plan_turn = actor
                    .state
                    .lock()
                    .await
                    .pending_inputs
                    .iter()
                    .any(|i| i.prompt_id.starts_with("plan-resume-"));
                assert_eq!(plan_turn, revises, "{answer}");
                assert_eq!(
                    actor.plan_mode.lock().is_awaiting_plan_approval(),
                    !revises,
                    "{answer}: an automatic cancel keeps the review owed"
                );
                assert!(
                    actor.plan_mode.lock().is_active(),
                    "{answer}: stays in plan mode"
                );
                responder.abort();
            })
            .await;
    }
}

/// R-451 (2): a prompt queued while the plan turn a restored review's decision started is running never cancels it:
/// not by auto send-now during a blocking wait, not by an explicit send-now. It waits behind it. The rule follows the
/// stored origin: a client's row named `plan-resume-*` is a `User` turn and is still sent over as before.
#[tokio::test(flavor = "current_thread")]
async fn a_queued_prompt_never_cancels_the_plan_turn() {
    for (origin, send_now) in [
        (crate::session::PromptOrigin::PlanResume, false),
        (crate::session::PromptOrigin::PlanResume, true),
        (crate::session::PromptOrigin::User, false),
    ] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (actor, _gateway_rx, _persistence_rx) = actor_with_channels().await;
                {
                    let mut state = actor.state.lock().await;
                    let mut front = user_item("plan-resume-1", "A");
                    front.input_origin = super::queue_mutation::InputOrigin::new(origin.clone());
                    state.pending_inputs.push_back(front);
                    state.running_task = Some(running_task_stub("plan-resume-1"));
                    state.front_message_committed = true;
                }
                *actor
                    .current_prompt_id
                    .lock()
                    .expect("current_prompt_id mutex poisoned") = Some("plan-resume-1".into());
                // The plan turn waits in a tool (a foreground subagent, an Await): auto send-now territory.
                actor.tool_context.blocking_wait_depth.set_depth_for_test(1);
                let (respond_to, _rx) = tokio::sync::oneshot::channel();
                let mut request = queue_input_request(
                    vec![acp::ContentBlock::Text(acp::TextContent::new("queued"))],
                    "user-row",
                    respond_to,
                );
                request.send_now = send_now;
                let cancel = actor.queue_input(request).await;
                let plan_turn = matches!(origin, crate::session::PromptOrigin::PlanResume);
                assert_eq!(cancel, !plan_turn, "{origin:?} send_now={send_now}");
                let state = actor.state.lock().await;
                let order: Vec<&str> = state
                    .pending_inputs
                    .iter()
                    .map(|i| i.prompt_id.as_str())
                    .collect();
                assert_eq!(order, ["plan-resume-1", "user-row"], "{origin:?}");
                if plan_turn {
                    assert!(
                        !state.pending_inputs[1].send_now,
                        "send_now={send_now}: the row waits behind the plan turn"
                    );
                    drop(state);
                    // Nor as a steer when the plan turn starts an interruptible wait (follow-up steer mode): a row of
                    // the front's owner, which a steer would otherwise take.
                    actor
                        .state
                        .lock()
                        .await
                        .pending_inputs
                        .insert(1, user_item("steer-row", "A"));
                    actor.promote_queued_as_interjections().await;
                    let state = actor.state.lock().await;
                    assert_eq!(
                        state.pending_inputs.len(),
                        3,
                        "send_now={send_now}: promoted as a steer"
                    );
                    drop(state);
                    assert!(
                        actor.pending_interjections.drain_all().is_empty(),
                        "send_now={send_now}: steered into the plan turn"
                    );
                }
            })
            .await;
    }
}

/// R-451 (2), Grok note: send-now of a row already queued, with a goal active, does not steer a running plan turn
/// either. The row stays queued behind it and nothing is injected. A `User` front with the same id still takes it.
#[tokio::test(flavor = "current_thread")]
async fn send_now_of_a_queued_row_never_steers_the_plan_turn_under_a_goal() {
    for origin in [
        crate::session::PromptOrigin::PlanResume,
        crate::session::PromptOrigin::User,
    ] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (actor, _gateway_rx, _persistence_rx) = actor_with_channels().await;
                {
                    let mut state = actor.state.lock().await;
                    let mut front = user_item("plan-resume-1", "A");
                    front.input_origin = super::queue_mutation::InputOrigin::new(origin.clone());
                    state.pending_inputs.push_back(front);
                    state.pending_inputs.push_back(user_item("user-row", "A"));
                    state.running_task = Some(running_task_stub("plan-resume-1"));
                    state.front_message_committed = true;
                }
                *actor
                    .current_prompt_id
                    .lock()
                    .expect("current_prompt_id mutex poisoned") = Some("plan-resume-1".into());
                actor.goal_tracker.lock().create_goal(
                    "goal".into(),
                    "objective".into(),
                    None,
                    0,
                    "2026-01-01T00:00:00Z".into(),
                    None,
                );
                let outcome = actor
                    .handle_interject_queued_prompt("user-row", 0, None, None)
                    .await;
                assert!(!outcome.cancel_running_turn, "{origin:?}: cancelled");
                let plan_turn = matches!(origin, crate::session::PromptOrigin::PlanResume);
                let order: Vec<String> = actor
                    .state
                    .lock()
                    .await
                    .pending_inputs
                    .iter()
                    .map(|i| i.prompt_id.clone())
                    .collect();
                let injected = actor.pending_interjections.drain_all();
                if plan_turn {
                    assert_eq!(
                        order,
                        ["plan-resume-1", "user-row"],
                        "the row left the queue"
                    );
                    assert!(injected.is_empty(), "steered into the plan turn");
                } else {
                    assert_eq!(
                        order,
                        ["plan-resume-1"],
                        "a User turn under a goal takes the row"
                    );
                    assert_eq!(injected.len(), 1);
                }
            })
            .await;
    }
}

/// Opus finding 2: a restore's hold taken while `maybe_start_running_task` is inside its awaits (after the first check)
/// still stops the start; the row stays queued with what it carries, and runs once the hold is released.
#[tokio::test(flavor = "current_thread")]
async fn a_hold_taken_during_the_start_awaits_stops_the_start() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _gateway_rx, _persistence_rx) = actor_with_channels().await;
            queue_row(&actor, "user-row").await;
            let (ack_tx, mut ack_rx) = tokio::sync::oneshot::channel::<()>();
            actor.state.lock().await.pending_inputs[0].persist_ack = Some(ack_tx);
            let hold = std::rc::Rc::new(std::cell::RefCell::new(None));
            let slot = hold.clone();
            let taker = actor.clone();
            super::peer_admit::set_after_resource_hook(move || {
                *slot.borrow_mut() = Some(super::tool_calls::PlanRestoreHold::new(taker));
            });
            let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
            SessionActor::maybe_start_running_task(actor.clone(), completion_tx.clone()).await;
            assert!(hold.borrow().is_some(), "the hook ran inside the start");
            assert_eq!(
                running_id(&actor).await,
                None,
                "started under a restore's hold"
            );
            assert!(
                actor.current_prompt_id.lock().unwrap().is_none(),
                "the aborted start left its prompt id"
            );
            {
                let state = actor.state.lock().await;
                assert_eq!(state.pending_inputs[0].prompt_id, "user-row");
                assert!(
                    state.pending_inputs[0].persist_ack.is_some(),
                    "the row lost its ack"
                );
            }
            assert!(ack_rx.try_recv().is_err(), "acked without a turn");
            drop(hold.borrow_mut().take());
            SessionActor::maybe_start_running_task(actor.clone(), completion_tx).await;
            assert_eq!(running_id(&actor).await.as_deref(), Some("user-row"));
        })
        .await;
}

/// Opus finding 3: the real `RestorePlanApproval` command takes the hold before the loop handles the next command, so
/// a `Prompt` sent right behind it starts nothing while the review is open; the abandon releases it and the row runs.
#[tokio::test(flavor = "current_thread")]
async fn a_prompt_right_behind_restore_plan_approval_waits_for_the_review() {
    // "prompt": a client's Prompt right behind the command. "reorder": a row already queued and a command whose arm starts
    // the queue with no await before the start, so the hold must already be taken by the arm itself.
    for trigger in ["prompt", "reorder"] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let (gateway_tx, mut gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let (actor, event_rx) =
                    create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
                let actor = Arc::new(actor);
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("plan.md"), "# Plan\n").unwrap();
                {
                    let mut tracker = actor.plan_mode.lock();
                    *tracker =
                        crate::session::plan_mode::PlanModeTracker::new(dir.path().to_path_buf());
                    tracker.activate_from_tool();
                    tracker.set_awaiting_plan_approval(true);
                }
                let (answer_tx, answer_rx) = tokio::sync::oneshot::channel::<()>();
                let (asked_tx, asked_rx) = tokio::sync::oneshot::channel::<()>();
                tokio::task::spawn_local(async move {
                    let (mut answer_rx, mut asked_tx) = (Some(answer_rx), Some(asked_tx));
                    while let Some(msg) = gateway_rx.recv().await {
                        match msg {
                            fuigo_acp_lib::AcpClientMessage::ExtMethod(args) => {
                                if let Some(tx) = asked_tx.take() {
                                    let _ = tx.send(());
                                }
                                if let Some(rx) = answer_rx.take() {
                                    let _ = rx.await;
                                }
                                let _ = args
                                    .response_tx
                                    .send(Ok(acp::ExtResponse::new(ext_response("abandoned"))));
                            }
                            fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                                let _ = args.response_tx.send(Ok(()));
                            }
                            _ => {}
                        }
                    }
                });
                let (cmd_tx, _chat_tx) =
                    super::startup_tasks_tests::spawn_run_session(actor.clone(), event_rx);
                let (respond_to, _result_rx) = tokio::sync::oneshot::channel();
                if trigger == "reorder" {
                    // Startup kicks the queue once MCP init is done. Let that find it empty: a row queued earlier could
                    // start before the loop reads its first command.
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    cmd_tx
                        .send(SessionCommand::GetToolOverrides { respond_to: tx })
                        .unwrap();
                    rx.await.unwrap();
                    actor.ensure_mcp_tools_initialized().await;
                    for _ in 0..20 {
                        tokio::task::yield_now().await;
                    }
                    queue_row(&actor, "user-row").await;
                }
                // Both sent before the loop runs: the hold must be in place when the next arm tries to start the queue.
                cmd_tx.send(SessionCommand::RestorePlanApproval).unwrap();
                if trigger == "reorder" {
                    cmd_tx
                        .send(SessionCommand::ReorderQueue {
                            ordered_ids: Vec::new(),
                        })
                        .unwrap();
                } else {
                    cmd_tx
                        .send(SessionCommand::Prompt {
                            peer_terminal: None,
                            prompt_id: "user-row".into(),
                            prompt_blocks: vec![acp::ContentBlock::Text(acp::TextContent::new(
                                "hi",
                            ))],
                            prompt_mode: PromptMode::Agent,
                            artifact_upload_ctx: None,
                            client_identifier: None,
                            screen_mode: None,
                            verbatim: true,
                            traceparent: None,
                            json_schema: None,
                            send_now: false,
                            admission: None,
                            origin: crate::session::PromptOrigin::User,
                            tool_overrides_update: None,
                            respond_to,
                            prompt_admitted: None,
                            persist_ack: None,
                            parsed_prompt_tx: None,
                        })
                        .unwrap();
                }
                tokio::time::timeout(std::time::Duration::from_secs(20), asked_rx)
                    .await
                    .expect("the restore asks for the review")
                    .unwrap();
                // Let the loop handle the Prompt fully.
                let queued = async {
                    loop {
                        let state = actor.state.lock().await;
                        if state
                            .pending_inputs
                            .iter()
                            .any(|i| i.prompt_id == "user-row")
                            || state.running_prompt_id().is_some()
                        {
                            return;
                        }
                        drop(state);
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(20), queued)
                    .await
                    .expect("the prompt reaches the queue");
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(
                    running_id(&actor).await,
                    None,
                    "started while the review is open"
                );
                assert!(
                    actor
                        .state
                        .lock()
                        .await
                        .pending_inputs
                        .iter()
                        .any(|i| i.prompt_id == "user-row"),
                    "the row must wait in the queue"
                );
                assert_eq!(actor.plan_restore_holds.get(), 1);
                answer_tx.send(()).unwrap();
                let started = async {
                    loop {
                        if actor.plan_restore_holds.get() == 0 {
                            let state = actor.state.lock().await;
                            if state.running_prompt_id() == Some("user-row")
                                || !state
                                    .pending_inputs
                                    .iter()
                                    .any(|i| i.prompt_id == "user-row")
                            {
                                return;
                            }
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                };
                tokio::time::timeout(std::time::Duration::from_secs(20), started)
                    .await
                    .expect("abandon releases the queue and the row starts");
            })
            .await;
    }
}

/// Queue a tracked peer row while a turn runs (so it queues, not starts); returns its prompt id.
async fn admit_peer_row(actor: &std::sync::Arc<SessionActor>, message_id: &str) -> String {
    let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
    match actor
        .admit_peer_message_for_test(
            crate::session::peer_message::test_envelope(message_id, "lane a", "peer"),
            completion_tx,
        )
        .await
    {
        crate::session::peer_message::PeerAdmission::Admitted { prompt_id } => prompt_id,
        other => panic!("peer row not admitted: {other:?}"),
    }
}

/// The running front with `origin`, as the turn a decision or a client started.
async fn run_front(actor: &SessionActor, id: &str, origin: crate::session::PromptOrigin) {
    let mut state = actor.state.lock().await;
    let mut front = user_item(id, "A");
    front.input_origin = super::queue_mutation::InputOrigin::new(origin);
    state.pending_inputs.push_back(front);
    state.running_task = Some(running_task_stub(id));
    state.front_message_committed = true;
    drop(state);
    *actor
        .current_prompt_id
        .lock()
        .expect("current_prompt_id mutex poisoned") = Some(id.into());
}

/// The running turn ends: its row leaves the queue and nothing runs.
async fn end_turn(actor: &SessionActor) {
    let mut state = actor.state.lock().await;
    state.pending_inputs.pop_front();
    state.running_task = None;
    drop(state);
    *actor
        .current_prompt_id
        .lock()
        .expect("current_prompt_id mutex poisoned") = None;
}

/// Whether the safe-point promote took the queued peer row into the running turn.
async fn peer_row_promoted(actor: &SessionActor, peer_id: &str) -> bool {
    actor.promote_parent_agent_messages().await;
    let queued = actor
        .state
        .lock()
        .await
        .pending_inputs
        .iter()
        .any(|i| i.prompt_id == peer_id);
    let injected = actor.pending_interjections.drain_all();
    assert_eq!(queued, injected.is_empty(), "the row both stayed and left");
    assert_eq!(
        actor.peer_admission.peer_turn_in_flight(),
        !queued,
        "peer-turn flag out of step with the row"
    );
    !queued
}

/// R-460 (1): a peer row queued while the plan turn a restored review's decision started is running is not promoted into
/// it (R-451: nothing steers a plan turn); it waits in the queue and the single start point runs it once the plan turn
/// ends. A `User` turn with the same id still takes the row at the safe point, as before.
#[tokio::test(flavor = "current_thread")]
async fn a_peer_row_never_steers_the_plan_turn_and_runs_after_it() {
    for origin in [
        crate::session::PromptOrigin::PlanResume,
        crate::session::PromptOrigin::User,
    ] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
                let (actor, _gateway_rx, _persistence_rx) = actor_with_channels().await;
                run_front(&actor, "plan-resume-1", origin.clone()).await;
                let peer_id = admit_peer_row(&actor, "m1").await;
                let plan_turn = matches!(origin, crate::session::PromptOrigin::PlanResume);
                assert_eq!(
                    peer_row_promoted(&actor, &peer_id).await,
                    !plan_turn,
                    "{origin:?}"
                );
                if plan_turn {
                    end_turn(&actor).await;
                    let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
                    SessionActor::maybe_start_running_task(actor.clone(), completion_tx).await;
                    assert_eq!(
                        running_id(&actor).await,
                        Some(peer_id),
                        "the peer row runs after the plan turn"
                    );
                }
            })
            .await;
    }
}

/// R-460 (1): while a plan approval is parked (the turn waits in `exit_plan_mode`) no peer row is promoted into that
/// turn; it runs through the start point when the turn ends. A review dismissed without a decision keeps only the
/// awaiting bit (KeepPending: owed, not parked), and ordinary turns then take peer rows as before.
#[tokio::test(flavor = "current_thread")]
async fn a_peer_row_waits_while_a_plan_approval_is_parked() {
    for parked in [true, false] {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let _on = crate::session::peer_message::force_peer_messaging_for_test(true);
                let (actor, _gateway_rx, _persistence_rx) = actor_with_channels().await;
                run_front(&actor, "user-turn", crate::session::PromptOrigin::User).await;
                actor.plan_mode.lock().set_awaiting_plan_approval(true);
                if parked {
                    actor
                        .pending_interactions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(
                            "exit-plan-1".to_string(),
                            (
                                crate::session::pending_interaction::PendingKind::PlanApproval,
                                None,
                            ),
                        );
                }
                let peer_id = admit_peer_row(&actor, "m1").await;
                assert_eq!(
                    peer_row_promoted(&actor, &peer_id).await,
                    !parked,
                    "parked={parked}"
                );
                if parked {
                    actor
                        .pending_interactions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    actor.plan_mode.lock().set_awaiting_plan_approval(false);
                    end_turn(&actor).await;
                    let (completion_tx, _completion_rx) = tokio::sync::mpsc::unbounded_channel();
                    SessionActor::maybe_start_running_task(actor.clone(), completion_tx).await;
                    assert_eq!(
                        running_id(&actor).await,
                        Some(peer_id),
                        "the peer row runs once the review is released"
                    );
                }
            })
            .await;
    }
}
