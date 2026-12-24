//! What a goal's token count is: every model request's full input and output, as its execution record charges them, not the
//! growth of the context. The status text, the goal panel, the turn-end check and the headless exit all read that count.
//!
//! The scripted replies report about 10k, 11k and 12k tokens, so the requests add up to far more than the context ever holds:
//! a budget placed between the two tells the counters apart.

use super::disk_full_tests::{
    TODO_ARGS, actor_with_mock_sampler_configured, block_on_session, current_thread_local,
    spawn_persistence_stub,
};
use super::goal_latch_tests::{keep_goal_active, run_text, start_goal};
use super::support::*;
use super::*;
use crate::acp_error::{EXECUTION_BUDGET_DENIED_CODE, ExecutionBudgetRule};
use crate::session::commands::PromptTurnResult;
use crate::session::execution_state::{Execution, TokenLimits};
use crate::session::goal_tracker::GoalStatus;
use crate::session::slash_commands::BuiltinAction;
use fuigo_sampling_types::{ExecutionAdmission, RequestPurpose, TokenUsage};
use fuigo_test_support::sse::{
    responses_api_reasoning_then_tool_call_events, responses_api_script_exact,
};
use fuigo_test_support::{MockInferenceServer, ScriptedResponse, SseEvent};
use std::sync::Arc;

/// Every `session/update` and `fuigo/session_notification` payload the client was sent.
type Sent = Arc<parking_lot::Mutex<Vec<serde_json::Value>>>;

fn capture_gateway(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> Sent {
    let sent = Sent::default();
    let sink = sent.clone();
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                    sink.lock()
                        .push(serde_json::to_value(&args.request).expect("serialize"));
                    let _ = args.response_tx.send(Ok(()));
                }
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                    if let Ok(value) = serde_json::from_str(args.params.get()) {
                        sink.lock().push(value);
                    }
                }
                _ => {}
            }
        }
    });
    sent
}

/// `events` whose final report says the request used `input` and `output` tokens. `context` is the last step's own input and
/// output, which a backend adds when it ran hosted tools inside the request.
fn reporting(
    mut events: Vec<SseEvent>,
    input: u64,
    output: u64,
    context: Option<(u64, u64)>,
) -> ScriptedResponse {
    for event in &mut events {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            continue;
        };
        if value["type"] == "response.completed" {
            value["response"]["usage"] = serde_json::json!({
                "input_tokens": input,
                "input_tokens_details": { "cached_tokens": 0 },
                "output_tokens": output,
                "output_tokens_details": { "reasoning_tokens": 0 },
                "total_tokens": input + output,
            });
            if let Some((input, output)) = context {
                value["response"]["usage"]["context_details"] =
                    serde_json::json!({ "input_tokens": input, "output_tokens": output });
            }
            event.data = value.to_string();
        }
    }
    ScriptedResponse::sse(events)
}

fn tool_round(call_id: &str, input: u64, output: u64) -> ScriptedResponse {
    let events = responses_api_reasoning_then_tool_call_events(
        "plan it",
        call_id,
        "todo_write",
        TODO_ARGS,
        "test",
    );
    reporting(events, input, output, None)
}

fn answer(input: u64, output: u64) -> ScriptedResponse {
    reporting(
        responses_api_script_exact("done", "test"),
        input,
        output,
        None,
    )
}

/// What the session loop does with the agent's own text (a slash command's output, a budget notice): pass it on to the client,
/// and acknowledge a flush.
fn forward_events(mut rx: tokio::sync::mpsc::UnboundedReceiver<SessionEvent>, sent: Sent) {
    tokio::task::spawn_local(async move {
        while let Some(event) = rx.recv().await {
            match event {
                SessionEvent::Notification(SessionNotification::Acp(notification)) => sent
                    .lock()
                    .push(serde_json::to_value(&*notification).expect("serialize")),
                SessionEvent::FlushReplay {
                    respond_to: Some(ack),
                } => {
                    let _ = ack.send(());
                }
                _ => {}
            }
        }
    });
}

struct Goal {
    actor: Arc<SessionActor>,
    sent: Sent,
    /// Kept so the scripted replies outlive the turn.
    _server: MockInferenceServer,
}

impl Goal {
    /// The text `/goal status` prints.
    async fn status_text(&self) -> String {
        self.sent.lock().clear();
        let ran = self
            .actor
            .execute_builtin_slash_command(BuiltinAction::GoalStatus, None)
            .await;
        assert!(ran.is_ok());
        drain_gateway_turns().await;
        self.sent
            .lock()
            .iter()
            .filter_map(|sent| sent.pointer("/update/content/text")?.as_str())
            .collect()
    }

    /// The totals the goal panel was sent, in order.
    async fn panel_totals(&self) -> Vec<i64> {
        drain_gateway_turns().await;
        self.sent
            .lock()
            .iter()
            .filter(|sent| sent["update"]["sessionUpdate"] == "goal_updated")
            .filter_map(|sent| sent["update"]["tokens_used"].as_i64())
            .collect()
    }

    fn status(&self) -> Option<GoalStatus> {
        self.actor.goal_tracker.lock().status()
    }

    /// `goal_id`'s record, opened as a turn of the goal opens it.
    async fn open_record(&self, run: &str) -> Arc<Execution> {
        Execution::open_goal(
            &self.actor.notifications.persistence_tx,
            run,
            &format!("{run}-goal"),
            "earlier-turn",
            u64::MAX,
            None,
            None,
            TokenLimits::default(),
            None,
        )
        .await
        .expect("execution is durable")
    }
}

/// One admitted and settled request of `execution`.
async fn charge(execution: &Execution, input: u32, output: u32) {
    let attempt = uuid::Uuid::new_v4().to_string();
    execution
        .admit(RequestPurpose::Work, attempt.clone())
        .await
        .unwrap();
    let usage = TokenUsage {
        prompt_tokens: input,
        completion_tokens: output,
        total_tokens: input + output,
        ..Default::default()
    };
    execution.settle(attempt, Some(usage)).await.unwrap();
}

/// Run `check` on an actor whose active goal `<run>-goal` has `token_budget`, with `replies` scripted for its model requests.
fn with_goal(
    run: &'static str,
    token_budget: Option<i64>,
    headless: bool,
    replies: Vec<ScriptedResponse>,
    check: impl AsyncFnOnce(Goal) + Send + 'static,
) {
    with_goal_engine(run, token_budget, headless, None, replies, check);
}

/// [`with_goal`] with goal mode on when `engine` says which: `Some(true)` the workflow engine, `Some(false)` the legacy one.
fn with_goal_engine(
    run: &'static str,
    token_budget: Option<i64>,
    headless: bool,
    engine: Option<bool>,
    replies: Vec<ScriptedResponse>,
    check: impl AsyncFnOnce(Goal) + Send + 'static,
) {
    block_on_session(move || {
        current_thread_local(async move {
            let server = MockInferenceServer::start()
                .await
                .expect("mock inference server");
            server.set_response("unscripted");
            for reply in replies {
                server.enqueue_response("/v1/responses", reply);
            }
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<fuigo_acp_lib::AcpClientMessage>();
            let sent = capture_gateway(gateway_rx);
            let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
            forward_events(event_rx, sent.clone());
            let (persistence_tx, persistence_rx) =
                tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            spawn_persistence_stub(persistence_rx, || Ok(()));
            let actor = actor_with_mock_sampler_configured(
                &server,
                run,
                persistence_tx,
                gateway_tx,
                None,
                None,
                |actor| {
                    keep_goal_active(actor);
                    actor.goal_enabled = engine.is_some();
                    actor.background_workflows_enabled = engine == Some(true);
                    actor.event_tx = event_tx;
                    actor.goal_planner_enabled = true;
                    actor.attach_non_interactive.set(headless);
                },
            )
            .await;
            start_goal(&actor, &format!("{run}-goal"), token_budget);
            check(Goal {
                actor,
                sent,
                _server: server,
            })
            .await;
            if let Some(execution) = Execution::current(run) {
                execution.release(run);
            }
        });
    });
}

async fn turn(goal: &Goal, run: &str) -> PromptTurnResult {
    run_text(&goal.actor, &format!("{run}-turn"), "work on the goal").await
}

#[test]
fn goal_status_counts_every_request_not_context_growth() {
    const RUN: &str = "goal-count-status";
    let replies = vec![
        tool_round("call-1", 10_000, 100),
        tool_round("call-2", 11_000, 200),
        answer(12_000, 300),
    ];
    with_goal(RUN, Some(1_000_000), false, replies, async |goal| {
        turn(&goal, RUN).await.expect("budget left");
        let text = goal.status_text().await;
        assert!(
            text.contains("Goal tokens used: 33600"),
            "three requests were charged 33600 tokens: {text}"
        );
        assert!(
            text.contains(
                "33600 of 1000000 (all input sent, cached input included, plus output)\n\
                 Planning counts only its final context size.\n"
            ),
            "{text}"
        );
    });
}

#[test]
fn the_goal_panel_follows_the_spend_during_the_turn_and_at_its_end() {
    const RUN: &str = "goal-count-panel";
    let replies = vec![
        tool_round("call-1", 10_000, 100),
        tool_round("call-2", 11_000, 200),
        answer(12_000, 300),
    ];
    with_goal(RUN, Some(1_000_000), false, replies, async |goal| {
        turn(&goal, RUN).await.expect("budget left");
        let during = goal.panel_totals().await;
        assert_eq!(
            during,
            [10_100, 21_300],
            "one update for each round that spent"
        );
        set_goal_harness_for_tests(&goal.actor);
        goal.actor.handle_turn_end(true, false).await;
        let totals = goal.panel_totals().await;
        assert_eq!(totals.last(), Some(&33_600), "{totals:?}");
        assert!(totals.is_sorted(), "the total never drops: {totals:?}");
    });
}

#[test]
fn a_budget_stop_mid_turn_leaves_the_goal_budget_limited_not_paused() {
    const RUN: &str = "goal-count-mid-turn-stop";
    let replies = vec![
        tool_round("call-1", 10_000, 100),
        tool_round("call-2", 11_000, 200),
        answer(12_000, 300),
    ];
    // More than the context holds at the end (12300), less than two requests were charged (21300).
    with_goal(RUN, Some(15_000), false, replies, async |goal| {
        let result = turn(&goal, RUN).await;
        let Err(err) = &result else {
            panic!("the budget stopped the turn, so it is not a success");
        };
        let wire = serde_json::to_value(err).unwrap();
        assert_eq!(wire["data"]["code"], EXECUTION_BUDGET_DENIED_CODE, "{wire}");
        let (_, _, pause) = SessionActor::post_turn_goal_degradation_plan(&result);
        goal.actor
            .apply_infra_pause_after_turn_err(pause.expect("a budget denial is an internal error"))
            .await;
        assert_eq!(goal.status(), Some(GoalStatus::BudgetLimited));
        drain_gateway_turns().await;
        let sent = serde_json::to_string(&*goal.sent.lock()).unwrap();
        assert!(sent.contains("Goal token budget reached"), "{sent}");
        assert!(!sent.contains("/goal resume to retry"), "{sent}");
    });
}

/// Counter-test: a turn error with budget left still pauses the goal, and `/goal resume` retries it.
#[test]
fn a_turn_error_with_budget_left_still_pauses_the_goal() {
    with_goal(
        "goal-count-error",
        Some(15_000),
        false,
        vec![],
        async |goal| {
            assert!(
                goal.actor
                    .apply_infra_pause_after_turn_err("Turn failed: upstream".into())
                    .await
            );
            assert_eq!(goal.status(), Some(GoalStatus::InfraPaused));
        },
    );
}

/// The goal harness on, with the legacy engine's `update_goal` tool registered beside `todo_write`.
async fn enter_goal_mode(actor: &SessionActor) {
    use fuigo_tools::implementations::fuigo_build::todo::TodoWriteTool;
    use fuigo_tools::implementations::fuigo_build::update_goal::UpdateGoalTool;
    use fuigo_tools::registry::types::ToolConfig;
    let agent = test_agent_with_tools(vec![
        ToolConfig::for_tool::<TodoWriteTool>(),
        ToolConfig::for_tool::<UpdateGoalTool>(),
    ])
    .await;
    *actor.agent.borrow_mut() = agent;
    set_goal_harness_for_tests(actor);
}

/// The request that spends the budget is the one that ends the round, so the goal is stopped budget-limited inside the turn.
/// Run in goal mode, as every session with a running goal is: each turn re-derives the harness from the config and toolset.
fn a_headless_goal_crossing_on_its_last_answer(run: &'static str, workflows: bool) {
    let mut replies = vec![tool_round("call-1", 10_000, 100), answer(11_000, 200)];
    if workflows {
        // The workflow engine's check after the round. It is not charged.
        let verdict =
            r#"{"decision":"continue","evidence":"not done","next_step":"go on","blocker_key":""}"#;
        replies.push(reporting(
            responses_api_script_exact(verdict, "test"),
            500,
            50,
            None,
        ));
    }
    with_goal_engine(
        run,
        Some(20_000),
        true,
        Some(workflows),
        replies,
        async move |goal| {
            enter_goal_mode(&goal.actor).await;
            let result = turn(&goal, run).await;
            assert!(goal.actor.goal_harness_enabled(), "fixture: goal mode held");
            let Err(err) = result else {
                panic!(
                    "21300 of 20000 tokens were charged, so the run is not a success; goal status {:?}; {}",
                    goal.status(),
                    goal._server.request_log_summary()
                );
            };
            let wire = serde_json::to_value(&err).unwrap();
            assert_eq!(wire["data"]["code"], EXECUTION_BUDGET_DENIED_CODE, "{wire}");
            assert_eq!(
                wire["data"]["rule"],
                ExecutionBudgetRule::TotalTokensExhausted.id(),
                "{wire}"
            );
            assert_eq!(wire["data"]["total_tokens_used"], 21_300, "{wire}");
            assert_eq!(wire["data"]["answer_completed"], true, "{wire}");
            assert_eq!(goal.status(), Some(GoalStatus::BudgetLimited));
        },
    );
}

#[test]
fn a_headless_goal_that_spends_its_budget_on_its_last_answer_is_denied_legacy_engine() {
    a_headless_goal_crossing_on_its_last_answer("goal-count-headless-legacy", false);
}

#[test]
fn a_headless_goal_that_spends_its_budget_on_its_last_answer_is_denied_workflow_engine() {
    a_headless_goal_crossing_on_its_last_answer("goal-count-headless-workflow", true);
}

/// Counter-test: only the turn the budget stopped reports the denial.
#[test]
fn a_headless_turn_after_the_budget_stop_is_not_denied() {
    const RUN: &str = "goal-count-headless-later";
    let replies = vec![answer(11_000, 200)];
    with_goal_engine(
        RUN,
        Some(20_000),
        true,
        Some(false),
        replies,
        async |goal| {
            enter_goal_mode(&goal.actor).await;
            goal.actor.goal_tracker.lock().budget_limit();
            turn(&goal, RUN)
                .await
                .expect("the goal was stopped before this turn");
        },
    );
}

/// The persisted total is behind the record after a crash. Pause and resume send the record's.
#[test]
fn pausing_and_resuming_a_goal_send_the_recorded_total() {
    const RUN: &str = "goal-count-pause-resume";
    with_goal(RUN, None, false, vec![], async |goal| {
        set_goal_harness_for_tests(&goal.actor);
        let execution = goal.open_record(RUN).await;
        charge(&execution, 10_000, 100).await;
        let ran = goal
            .actor
            .execute_builtin_slash_command(BuiltinAction::GoalPause, None)
            .await;
        assert!(ran.is_ok());
        assert_eq!(goal.panel_totals().await.last(), Some(&10_100));
        charge(&execution, 11_000, 200).await;
        let _ = goal.actor.resume_goal().await;
        assert_eq!(goal.panel_totals().await.last(), Some(&21_300));
        execution.release(RUN);
    });
}

/// After a restart nothing is in memory: the goal is idle, its tracker holds an old, lower total, and no turn has run.
#[test]
fn goal_status_after_restart_reads_the_saved_record() {
    const RUN: &str = "goal-count-restart";
    with_goal(RUN, None, false, vec![], async |goal| {
        let execution = goal.open_record(RUN).await;
        charge(&execution, 10_000, 100).await;
        charge(&execution, 11_000, 200).await;
        execution.terminal(true).await.unwrap();
        execution.release(RUN);
        drop(execution);
        assert!(Execution::current(RUN).is_none(), "fixture: no live turn");
        let text = goal.status_text().await;
        assert!(text.contains("Goal tokens used: 21300 ("), "{text}");
    });
}

#[test]
fn a_hosted_tool_request_is_charged_input_plus_output() {
    const RUN: &str = "goal-count-hosted";
    // Three steps inside one request: 60000 in and 1000 out over all of them, 20500 in the last step's context.
    let reply = reporting(
        responses_api_script_exact("done", "test"),
        60_000,
        1_000,
        Some((20_000, 500)),
    );
    with_goal(RUN, None, false, vec![reply], async |goal| {
        turn(&goal, RUN).await.expect("no budget");
        let record = goal.open_record(RUN).await.snapshot().await.unwrap();
        assert_eq!(record.total_tokens, 61_000);
        assert_eq!(
            goal.actor.chat_state_handle.get_total_tokens().await,
            20_500,
            "the context size is still the last step's"
        );
    });
}

#[test]
fn child_spend_is_counted_once_in_the_goal_total() {
    const RUN: &str = "goal-count-child";
    const CHILD: &str = "goal-count-child-session";
    with_goal(RUN, None, false, vec![], async |goal| {
        let parent = goal.open_record(RUN).await;
        charge(&parent, 10_000, 100).await;
        let grant = parent.grant_child(CHILD, None, false).await.unwrap();
        let child = Execution::open(
            &goal.actor.notifications.persistence_tx,
            CHILD,
            "child-prompt",
            "child-prompt",
            u64::MAX,
            None,
            None,
            TokenLimits::default(),
            Some(grant),
        )
        .await
        .unwrap();
        charge(&child, 5_000, 50).await;
        goal.actor.subagent_token_records.lock().insert(
            CHILD.to_string(),
            SubagentTokenRecord {
                goal_id: Some(format!("{RUN}-goal")),
                resume_anchor_cumulative: 0,
                last_cumulative_reported: 5_050,
                model: None,
                finished: true,
            },
        );
        let text = goal.status_text().await;
        assert!(text.contains("Goal tokens used: 15150 ("), "{text}");
        child.release(CHILD);
    });
}

/// Compaction and rewind shrink the context. Neither gives tokens back.
#[test]
fn a_smaller_context_does_not_lower_the_goal_total() {
    const RUN: &str = "goal-count-shrink";
    let replies = vec![tool_round("call-1", 10_000, 100), answer(11_000, 200)];
    with_goal(RUN, None, false, replies, async |goal| {
        turn(&goal, RUN).await.expect("no budget");
        goal.actor.chat_state_handle.replace_conversation(vec![]);
        goal.actor.chat_state_handle.record_token_usage(50);
        let text = goal.status_text().await;
        assert!(text.contains("Goal tokens used: 21300 ("), "{text}");
    });
}
