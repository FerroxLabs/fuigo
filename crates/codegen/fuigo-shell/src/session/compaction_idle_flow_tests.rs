//! Idle compaction flow tests (design (g), C2), on the mock-sampler harness of
//! `compaction_inline_auto_compact_flow_tests.rs`.
use super::super::compaction::inline_auto_compact_flow_tests::{
    await_fixture_observations, create_test_actor, with_compaction_test,
};
use super::super::*;
use super::IdleCompactOutcome;
use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
use fuigo_test_support::{
    InferenceEndpoint, InferenceRequestMatcher, MockInferenceServer, ScriptedResponse,
};
use std::time::Duration;
use tokio::sync::mpsc;

const WINDOW: u64 = 1_000_000;
/// About 225K estimated tokens: over [`super::IDLE_COMPACT_MIN_TOKENS`], far under the 85% threshold.
const OVER_MIN_CHARS: usize = 900_000;

fn history(chars: usize) -> Vec<ConversationItem> {
    vec![
        ConversationItem::system("sys"),
        ConversationItem::user("read the repository"),
        ConversationItem::assistant("x".repeat(chars)),
        ConversationItem::user("and the tests?"),
        ConversationItem::assistant("they pass"),
    ]
}

/// An interactive session with two-pass and idle compaction on, its history at `chars`, and the idle extension
/// installed at a 20 ms delay.
async fn idle_actor(
    chars: usize,
) -> (
    Arc<SessionActor>,
    MockInferenceServer,
    mpsc::UnboundedReceiver<PersistenceMsg>,
) {
    idle_actor_with(chars, |_, _| {}).await
}

/// [`idle_actor`], with `shape` applied before the actor is shared.
async fn idle_actor_with(
    chars: usize,
    shape: impl FnOnce(&mut SessionActor, &MockInferenceServer),
) -> (
    Arc<SessionActor>,
    MockInferenceServer,
    mpsc::UnboundedReceiver<PersistenceMsg>,
) {
    let (gateway, _) = mpsc::unbounded_channel();
    let (persistence, observed) = mpsc::unbounded_channel();
    let mut actor = create_test_actor(0, WINDOW, 85, gateway, persistence).await;
    actor.compaction.verbatim_input = false;
    actor.startup_hints.idle_compaction = true;
    let server = MockInferenceServer::start().await.unwrap();
    server.set_response("Summary of prior work. ".repeat(30));
    let chat = &actor.chat_state_handle;
    let mut config = chat.get_sampling_config().await.unwrap();
    config.base_url = server.url();
    chat.update_sampling_config(config);
    chat.replace_conversation(history(chars));
    shape(&mut actor, &server);
    let actor = Arc::new_cyclic(move |weak| {
        actor.extension_registry = super::super::extensions::idle_compaction_test_registry(
            weak.clone(),
            Duration::from_millis(20),
        );
        actor
    });
    enable_two_pass(&actor);
    (actor, server, observed)
}

fn enable_two_pass(actor: &SessionActor) {
    let mut agent_slot = actor.agent.borrow_mut();
    let agent = &*agent_slot;
    let mut policy = agent.compaction_policy().clone();
    policy.two_pass_enabled = true;
    let rebuilt = fuigo_agent::Agent::new(
        agent.definition().clone(),
        agent.prompt_context().clone(),
        agent.system_prompt().to_string(),
        std::sync::Arc::clone(agent.tool_bridge()),
        agent.reminder_policy().clone(),
        policy,
        vec![],
        false,
    );
    *agent_slot = rebuilt;
}

/// Two tools, so every compaction request carries a `tool_choice`.
fn seed_tools(actor: &SessionActor) {
    let tool = |name: &str| fuigo_sampling_types::ToolSpec {
        name: name.into(),
        description: Some("a tool".into()),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
        freeform: None,
    };
    *actor.last_sent_tool_specs.borrow_mut() = Some(vec![tool("read_file"), tool("edit_file")]);
}

/// Cache NOTE₁ the way the threshold prefire does.
async fn seed_note1(actor: &Arc<SessionActor>) {
    let settings = actor.compaction_sampling_snapshot().await.unwrap();
    assert!(actor.compaction.prefire.try_begin());
    actor
        .run_prefire_pass1(&settings, actor.compaction.tool_choice, false)
        .await;
    assert!(actor.compaction.prefire.has_cache(), "pass-1 cached NOTE1");
}

fn compaction_requests(server: &MockInferenceServer) -> Vec<serde_json::Value> {
    server.request_bodies()
}

async fn fuigo_updates(
    actor: &SessionActor,
    observed: &mut mpsc::UnboundedReceiver<PersistenceMsg>,
) -> Vec<FuigoSessionUpdate> {
    await_fixture_observations(actor).await;
    std::iter::from_fn(|| observed.try_recv().ok())
        .filter_map(|message| match message {
            PersistenceMsg::Update(crate::session::storage::SessionUpdate::Fuigo(notification)) => {
                Some(notification.update)
            }
            _ => None,
        })
        .collect()
}

fn is_compacted(conversation: &[ConversationItem]) -> bool {
    conversation
        .iter()
        .all(|item| item.text_content().len() < OVER_MIN_CHARS / 2)
}

async fn end_turn(actor: &SessionActor) {
    for contributor in actor.extension_registry.turn_lifecycle_contributors() {
        contributor
            .on_turn_done(&fuigo_agent_lifecycle::TurnDoneInput)
            .await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn idle_compaction_runs_pass1_then_pass2_once_after_delay_at_200k() {
    with_compaction_test(async {
        let (actor, server, mut observed) = idle_actor(OVER_MIN_CHARS).await;
        end_turn(&actor).await;
        actor.emit_session_idle_if_idle().await;
        assert!(
            compaction_requests(&server).is_empty(),
            "nothing before the delay"
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            while !is_compacted(&actor.chat_state_handle.get_conversation().await) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the idle timer compacted the history");
        assert_eq!(
            compaction_requests(&server).len(),
            2,
            "pass-1 and pass-2, nothing else"
        );
        // Settling idle again without a turn ending makes no second attempt.
        actor.emit_session_idle_if_idle().await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(compaction_requests(&server).len(), 2);
        let updates = fuigo_updates(&actor, &mut observed).await;
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, FuigoSessionUpdate::AutoCompactCompleted { .. }))
        );
        assert!(
            !updates
                .iter()
                .any(|u| matches!(u, FuigoSessionUpdate::AutoCompactStarted { .. })),
            "R-428 (3): an idle compaction sends no Started"
        );
    })
    .await;
}

/// Both passes draw on one allowance: with two sends, the first pass leaves too little to start the second.
#[tokio::test(flavor = "current_thread")]
async fn idle_passes_share_the_send_limit() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    let _limit = fuigo_test_support::EnvGuard::set("FUIGO_MAX_SENDS_PER_STEP", "2");
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        actor.idle_compact().await;
        assert_eq!(compaction_requests(&server).len(), 1);
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn idle_does_nothing_below_200k() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(100_000).await;
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_below_min")
        );
        assert!(compaction_requests(&server).is_empty());
        assert!(!actor.compaction.prefire.has_cache());
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn idle_apply_compacts_with_cached_note1_and_one_pass2_sample() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let before = compaction_requests(&server).len();
        assert_eq!(actor.idle_compact().await, IdleCompactOutcome::Applied);
        assert_eq!(
            compaction_requests(&server).len(),
            before + 1,
            "one pass-2 sample, no second pass-1"
        );
        assert!(is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
    })
    .await;
}

/// R-428 (4) skips the memory flush, not the count: the idle apply is numbered like any other compaction.
#[tokio::test(flavor = "current_thread")]
async fn idle_apply_counts_as_a_compaction() {
    with_compaction_test(async {
        let (actor, _server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let count = || {
            actor
                .compaction
                .count
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = count();
        let signals = signal_compactions(&actor).await;
        assert_eq!(actor.idle_compact().await, IdleCompactOutcome::Applied);
        assert_eq!(count(), before + 1);
        assert_eq!(
            signal_compactions(&actor).await,
            signals + 1,
            "the session signals count it once"
        );
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn turn_start_cancels_idle_apply_and_keeps_note1() {
    with_compaction_test(async {
        // A real sampler, so the prompt's turn reaches the server.
        let (event_tx, event_rx) = mpsc::unbounded_channel::<fuigo_sampler::SamplingEvent>();
        let (actor, server, mut observed) = idle_actor_with(OVER_MIN_CHARS, |actor, server| {
            actor.sampler_handle = fuigo_sampler::SamplerActor::spawn(
                fuigo_sampler::SamplerConfig {
                    base_url: server.url(),
                    model: "test".to_string(),
                    context_window: WINDOW,
                    max_retries: Some(0),
                    idle_timeout_secs: Some(30),
                    ..Default::default()
                },
                fuigo_sampler::RetryPolicy {
                    max_retries: 0,
                    rate_limit_retry_threshold: 0,
                    ..Default::default()
                },
                event_tx,
            );
        })
        .await;
        tokio::task::spawn_local({
            let drainer = Arc::clone(&actor);
            let mut event_rx = event_rx;
            async move {
                while let Some(event) = event_rx.recv().await {
                    drainer.handle_sampling_event(event).await;
                }
            }
        });
        seed_note1(&actor).await;
        let mut pass2 = server.expect_response_blocked(
            "idle pass-2 held",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(fuigo_test_support::sse::chat_completion_script_exact(
                &"Summary of prior work. ".repeat(30),
                "test-model",
            )),
        );
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass2.wait_blocked())
            .await
            .unwrap();
        let held = server.requests().len();
        // The real prompt entry: its turn start reaches the extension, which cancels the apply.
        let turn = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move {
                Box::pin(actor.handle_prompt(
                    "idle-return-1",
                    vec![acp::ContentBlock::from("I am back".to_string())],
                    PromptMode::Agent,
                    None,
                    None,
                    None,
                    None,
                    false,
                    false,
                    None,
                    None,
                    None,
                ))
                .await
            }
        });
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle)
            .await
            .expect("the idle apply stops without waiting for its request")
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Cancelled);
        let turn = tokio::time::timeout(Duration::from_secs(20), turn)
            .await
            .expect("the prompt ran")
            .unwrap();
        assert!(turn.is_ok(), "the prompt turn ended normally: {turn:?}");
        let after: Vec<_> = server.requests().into_iter().skip(held).collect();
        let first = after
            .iter()
            .find(|entry| entry.body.is_some())
            .expect("the prompt sampled");
        assert!(
            first.header("x-fuigo-turn-idx").is_some(),
            "the prompt's sample is the first model call after the turn start: {:?}",
            first.path
        );
        assert!(
            actor.compaction.prefire.has_cache(),
            "NOTE1 survives the cancel"
        );
        assert!(!actor.compaction.is_suppressed());
        assert!(
            !actor.compaction.idle.disabled_for_session.get(),
            "a cancel is not a failure"
        );
        assert!(
            !fuigo_updates(&actor, &mut observed)
                .await
                .iter()
                .any(|u| matches!(
                    u,
                    FuigoSessionUpdate::AutoCompactCancelled { .. }
                        | FuigoSessionUpdate::AutoCompactFailed { .. }
                )),
            "an idle cancel shows nothing"
        );
        pass2.release();
    })
    .await;
}

/// The turn start returns only once the cancelled apply has dropped its cancel scope: the returning turn's own
/// threshold compaction then gets a fresh token, never the idle apply's cancelled one (which would cancel it and
/// suppress auto-compaction for the session).
#[tokio::test(flavor = "current_thread")]
async fn turn_start_waits_for_the_cancelled_idle_apply_to_unwind() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let mut pass2 = server.expect_response_blocked(
            "idle pass-2 held",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(fuigo_test_support::sse::chat_completion_script_exact(
                &"Summary of prior work. ".repeat(30),
                "test-model",
            )),
        );
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass2.wait_blocked())
            .await
            .unwrap();
        assert!(actor.compaction.idle.applying.get());
        tokio::time::timeout(Duration::from_secs(5), actor.cancel_idle_apply())
            .await
            .expect("the cancelled apply unwinds without its request");
        assert!(!actor.compaction.idle.applying.get(), "the apply has ended");
        let (token, scope) = actor.compaction.cancel.enter();
        assert!(
            !token.is_cancelled(),
            "the turn's own compaction starts with a fresh token"
        );
        drop(scope);
        assert_eq!(idle.await.unwrap(), IdleCompactOutcome::Cancelled);
        pass2.release();
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn no_idle_compaction_in_headless_noninteractive_or_subagent() {
    with_compaction_test(async {
        for shape in [
            "headless",
            "non_interactive",
            "attach_non_interactive",
            "subagent",
        ] {
            let (actor, server, _observed) = idle_actor_with(OVER_MIN_CHARS, |actor, _| {
                let hints = &mut actor.startup_hints;
                match shape {
                    "headless" => hints.headless_session = true,
                    "non_interactive" => hints.non_interactive = true,
                    "subagent" => hints.is_subagent = true,
                    _ => actor.attach_non_interactive.set(true),
                }
            })
            .await;
            assert!(!actor.idle_compaction_allowed(), "{shape}");
            assert_eq!(
                actor.idle_compact().await,
                IdleCompactOutcome::Skipped("skipped_non_interactive"),
                "{shape}"
            );
            assert!(compaction_requests(&server).is_empty(), "{shape}");
        }
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn suppressed_or_backup_owed_blocks_idle_compaction() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        actor.compaction.auto_compact_suppressed.store(
            crate::session::compaction_config::SUPPRESS_TURN,
            std::sync::atomic::Ordering::Relaxed,
        );
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_suppressed")
        );
        let (actor, server_owed, _observed) = idle_actor(OVER_MIN_CHARS).await;
        crate::session::storage::jsonl::load_repair::owe_backup_for_test(
            &crate::session::persistence::session_dir(&actor.session_info)
                .join(crate::session::storage::CHAT_HISTORY_FILE),
        );
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_suppressed")
        );
        assert!(compaction_requests(&server).is_empty());
        assert!(compaction_requests(&server_owed).is_empty());
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn feature_off_never_fires() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor_with(OVER_MIN_CHARS, |actor, _| {
            actor.startup_hints.idle_compaction = false;
        })
        .await;
        end_turn(&actor).await;
        actor.emit_session_idle_if_idle().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            compaction_requests(&server).is_empty(),
            "the timer never armed"
        );
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_feature_off")
        );
        assert!(compaction_requests(&server).is_empty());
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn failed_idle_attempt_disables_idle_compaction_for_the_session() {
    with_compaction_test(async {
        // Pass-1 refused.
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let refused = server.expect_response(
            "pass-1 refused",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::json(
                400,
                serde_json::json!({"error": {"message": "invalid request"}}),
            ),
        );
        assert_eq!(actor.idle_compact().await, IdleCompactOutcome::Failed);
        refused.assert_satisfied();
        assert!(actor.compaction.idle.disabled_for_session.get());
        assert!(
            !actor.idle_compaction_allowed(),
            "the extension arms no timer again"
        );
        let sent = compaction_requests(&server).len();
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_disabled")
        );
        assert_eq!(compaction_requests(&server).len(), sent);
    })
    .await;
}

/// A failed idle pass-2 never falls into the single-pass summary; it is the failure that ends idle
/// compaction for the session, and the NOTE₁ it paid for stays cached.
#[tokio::test(flavor = "current_thread")]
async fn failed_idle_pass2_makes_no_single_pass_request() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let before = compaction_requests(&server).len();
        let refused = server.expect_response(
            "pass-2 refused",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::json(
                400,
                serde_json::json!({"error": {"message": "invalid request"}}),
            ),
        );
        assert_eq!(actor.idle_compact().await, IdleCompactOutcome::Failed);
        refused.assert_satisfied();
        assert_eq!(
            compaction_requests(&server).len(),
            before + 1,
            "the pass-2 request only, no single-pass summary"
        );
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
        assert!(actor.compaction.idle.disabled_for_session.get());
        assert!(
            actor.compaction.prefire.has_cache(),
            "NOTE1 kept for the next compaction"
        );
    })
    .await;
}

/// A pass-2 summary the model cut off at its output limit is incomplete: idle compaction never commits it.
#[tokio::test(flavor = "current_thread")]
async fn truncated_idle_pass2_summary_is_not_committed() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let cut_off = fuigo_test_support::sse::chat_completion_script_exact(
            &"Summary of prior work. ".repeat(40),
            "test-model",
        )
        .into_iter()
        .map(|mut event| {
            event.data = event
                .data
                .replace("\"finish_reason\":\"stop\"", "\"finish_reason\":\"length\"");
            event
        })
        .collect();
        let truncated = server.expect_response(
            "pass-2 cut off at the length limit",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(cut_off),
        );
        assert_eq!(actor.idle_compact().await, IdleCompactOutcome::Failed);
        truncated.assert_satisfied();
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn turn_during_pass1_skips_apply_and_keeps_note1() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let mut pass1 = server.expect_response_blocked(
            "idle pass-1 held",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::sse(fuigo_test_support::sse::chat_completion_script_exact(
                &"Summary of prior work. ".repeat(30),
                "test-model",
            )),
        );
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass1.wait_blocked())
            .await
            .unwrap();
        // A prompt arrives: the session is busy from here on.
        actor
            .state
            .lock()
            .await
            .pending_inputs
            .push_back(super::super::support::user_item("idle-return", "I am back"));
        actor.cancel_idle_apply().await;
        pass1.release();
        assert_eq!(
            idle.await.unwrap(),
            IdleCompactOutcome::Skipped("skipped_turn_started")
        );
        assert_eq!(compaction_requests(&server).len(), 1, "no pass-2");
        assert!(
            actor.compaction.prefire.has_cache(),
            "NOTE1 is there for the turn"
        );
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
    })
    .await;
}

#[tokio::test(flavor = "current_thread")]
async fn idle_samples_force_tool_choice_none_and_prefire_keeps_configured_choice() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_tools(&actor);
        assert_eq!(
            actor.compaction.tool_choice,
            crate::util::config::CompactionToolChoice::Auto
        );
        seed_note1(&actor).await;
        actor.compaction.prefire.clear();
        assert_eq!(actor.idle_compact().await, IdleCompactOutcome::Applied);
        let choices: Vec<_> = compaction_requests(&server)
            .iter()
            .map(|body| body["tool_choice"].clone())
            .collect();
        assert_eq!(
            choices,
            [
                serde_json::json!("auto"),
                serde_json::json!("none"),
                serde_json::json!("none")
            ],
            "threshold prefire, then idle pass-1 and pass-2"
        );
    })
    .await;
}

/// The extension holds the session weakly: a dropped session neither arms nor fires.
#[tokio::test(flavor = "current_thread")]
async fn a_dropped_session_does_not_fire() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let registry = super::super::extensions::idle_compaction_test_registry(
            Arc::downgrade(&actor),
            Duration::from_millis(20),
        );
        for contributor in registry.turn_lifecycle_contributors() {
            contributor
                .on_turn_done(&fuigo_agent_lifecycle::TurnDoneInput)
                .await;
        }
        for contributor in registry.session_lifecycle_contributors() {
            contributor
                .on_session_idle(&fuigo_agent_lifecycle::SessionIdleInput)
                .await;
        }
        let weak = Arc::downgrade(&actor);
        drop(actor);
        assert_eq!(
            weak.strong_count(),
            0,
            "the armed timer keeps no session alive"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(compaction_requests(&server).is_empty());
    })
    .await;
}

/// NOTE 5 of the part-one review: a credential change while the pass-2 request runs does not make the single-pass
/// failure after it stale. The revision is taken after the two-pass apply, whose own preflight can refresh credentials.
#[tokio::test(flavor = "current_thread")]
async fn credential_change_during_pass2_still_suppresses_a_failed_summary() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let chat = &actor.chat_state_handle;
        seed_note1(&actor).await;
        let mut pass2 = server.expect_response_blocked(
            "pass-2 refused after a credential change",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::json(
                400,
                serde_json::json!({"error": {"message": "invalid request"}}),
            ),
        );
        let single = server.expect_response(
            "single-pass refused",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::json(
                400,
                serde_json::json!({"error": {"message": "invalid request"}}),
            ),
        );
        let settings = actor.compaction_sampling_snapshot().await.unwrap();
        let (result, ()) = tokio::join!(
            actor.run_auto_compaction(settings.attempt(240_000), false),
            async {
                tokio::time::timeout(Duration::from_secs(5), pass2.wait_blocked())
                    .await
                    .unwrap();
                let mut credentials = chat.get_credentials().await;
                credentials.api_key = Some("rotated-test-key".into());
                chat.update_credentials(credentials);
                pass2.release();
            }
        );
        result.expect_err("both summaries were refused");
        pass2.assert_satisfied();
        single.assert_satisfied();
        assert!(
            actor.compaction.is_suppressed(),
            "the single-pass failure is the session's own, not stale"
        );
    })
    .await;
}

/// The turn start as the turn loop runs it: every turn-lifecycle contributor, so the idle extension's own.
async fn start_turn(actor: &SessionActor) {
    for contributor in actor.extension_registry.turn_lifecycle_contributors() {
        contributor
            .on_turn_start(&fuigo_agent_lifecycle::TurnStartInput::new(false))
            .await;
    }
}

fn held_summary(
    server: &MockInferenceServer,
    name: &str,
) -> fuigo_test_support::InferenceExpectation {
    server.expect_response_blocked(
        name,
        InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
        ScriptedResponse::sse(fuigo_test_support::sse::chat_completion_script_exact(
            &"Summary of prior work. ".repeat(30),
            "test-model",
        )),
    )
}

/// Holds the idle apply after its last check, just before its commit; returns (reached, release).
fn hold_before_commit(
    actor: &SessionActor,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (reached_tx, reached) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    actor
        .compaction
        .idle
        .hold_before_commit
        .replace(Some((reached_tx, release_rx)));
    (reached, release)
}

fn shows_a_failure(updates: &[FuigoSessionUpdate]) -> bool {
    updates.iter().any(|u| {
        matches!(
            u,
            FuigoSessionUpdate::AutoCompactFailed { .. }
                | FuigoSessionUpdate::AutoCompactCancelled { .. }
        )
    })
}

/// The user's /compact (the `fuigo/compact_conversation` arm) cancels a running idle apply and waits for it,
/// then runs its own summary on the cached NOTE₁: it neither fails nor pays a single-pass summary because of idle work.
#[tokio::test(flavor = "current_thread")]
async fn a_user_compact_cancels_the_idle_apply_and_runs_on_note1() {
    with_compaction_test(async {
        let (actor, server, mut observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let before = compaction_requests(&server).len();
        let mut pass2 = held_summary(&server, "idle pass-2 held");
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass2.wait_blocked())
            .await
            .unwrap();
        let manual = tokio::time::timeout(Duration::from_secs(10), actor.run_user_compact(None))
            .await
            .expect("the user's /compact never waits on the idle request");
        assert!(manual.is_ok(), "the user's /compact succeeds: {manual:?}");
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle)
            .await
            .expect("the idle apply ended before the user's /compact ran")
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Cancelled);
        assert!(is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
        assert_eq!(
            compaction_requests(&server).len(),
            before + 2,
            "the cancelled idle pass-2 and the user's own pass-2 on NOTE1, no single-pass summary"
        );
        assert!(!actor.compaction.idle.disabled_for_session.get());
        assert!(!shows_a_failure(
            &fuigo_updates(&actor, &mut observed).await
        ));
        pass2.release();
    })
    .await;
}

/// Idle work never starts while another compaction runs.
#[tokio::test(flavor = "current_thread")]
async fn idle_work_never_starts_beside_a_running_compaction() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let mut held = held_summary(&server, "user /compact held");
        let manual = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.run_user_compact(None).await }
        });
        tokio::time::timeout(Duration::from_secs(5), held.wait_blocked())
            .await
            .unwrap();
        let sent = compaction_requests(&server).len();
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_compaction_running")
        );
        assert_eq!(compaction_requests(&server).len(), sent, "no idle request");
        held.release();
        let manual = tokio::time::timeout(Duration::from_secs(10), manual)
            .await
            .unwrap()
            .unwrap();
        assert!(manual.is_ok(), "{manual:?}");
    })
    .await;
}

/// The remote switch is read again when the idle timer fires and before the second pass, so turning it off
/// reaches an open session: here while its pass-1 runs.
#[tokio::test(flavor = "current_thread")]
async fn the_remote_switch_off_reaches_an_open_session_before_the_second_pass() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor_with(OVER_MIN_CHARS, |actor, _| {
            actor.startup_hints.idle_compaction_sources =
                Some(fuigo_config_types::FeatureSources::default());
        })
        .await;
        assert!(actor.idle_compaction_allowed(), "built on: default on");
        let mut pass1 = held_summary(&server, "idle pass-1 held");
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass1.wait_blocked())
            .await
            .unwrap();
        // The process receives fresh remote settings (as on a login or a new session) with the switch off.
        let off = crate::util::config::RemoteSettings {
            idle_compaction_enabled: Some(false),
            ..Default::default()
        };
        crate::agent::config::apply_remote_settings_side_effects(Some(&off));
        pass1.release();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        let allowed_after = actor.idle_compaction_allowed();
        let next = actor.idle_compact().await;
        crate::agent::config::apply_remote_settings_side_effects(None);
        assert_eq!(outcome, IdleCompactOutcome::Skipped("skipped_feature_off"));
        assert_eq!(compaction_requests(&server).len(), 1, "no second pass");
        assert!(!allowed_after, "the timer arms no more");
        assert_eq!(next, IdleCompactOutcome::Skipped("skipped_feature_off"));
        assert!(!actor.compaction.idle.disabled_for_session.get());
    })
    .await;
}

/// A commit the history moved on under (here a credential refresh during the apply), or a cached NOTE₁ that
/// no longer matches, is Skipped: no failure line, idle compaction stays on.
#[tokio::test(flavor = "current_thread")]
async fn a_stale_commit_or_a_stale_note1_is_skipped_not_failed() {
    with_compaction_test(async {
        // A stale commit.
        let (actor, _server, mut observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let (reached, release) = hold_before_commit(&actor);
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .unwrap()
            .unwrap();
        let chat = &actor.chat_state_handle;
        let mut credentials = chat.get_credentials().await;
        credentials.api_key = Some("rotated-test-key".into());
        chat.update_credentials(credentials);
        release.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Skipped("skipped_stale"));
        assert!(!is_compacted(&chat.get_conversation().await));
        assert!(!actor.compaction.idle.disabled_for_session.get());
        assert!(actor.idle_compaction_allowed());
        assert!(!actor.compaction.is_suppressed());
        assert!(!shows_a_failure(
            &fuigo_updates(&actor, &mut observed).await
        ));

        // A cached NOTE₁ whose prefix is no longer the history's.
        let (actor, server, mut observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let mut moved = history(OVER_MIN_CHARS);
        moved[1] = ConversationItem::user("read the other repository");
        actor.chat_state_handle.replace_conversation(moved);
        let sent = compaction_requests(&server).len();
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_stale")
        );
        assert_eq!(compaction_requests(&server).len(), sent, "nothing paid");
        assert!(!actor.compaction.idle.disabled_for_session.get());
        assert!(!shows_a_failure(
            &fuigo_updates(&actor, &mut observed).await
        ));
    })
    .await;
}

/// A turn start waits for a cancelled apply that does not unwind at most the bound, then goes on; the late
/// commit is refused and the history keeps the turn's prompt, uncompacted. The turn's own compaction gets a fresh token.
#[tokio::test(flavor = "current_thread")]
async fn the_turn_start_wait_is_bounded_and_a_late_commit_is_refused() {
    with_compaction_test(async {
        let (actor, _server, mut observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let (reached, release) = hold_before_commit(&actor);
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .unwrap()
            .unwrap();
        assert!(actor.compaction.idle.applying.get());
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(5), start_turn(&actor))
            .await
            .expect("the turn start waits at most the bound");
        assert!(started.elapsed() >= super::IDLE_APPLY_UNWIND_BOUND);
        let (token, scope) = actor.compaction.cancel.enter();
        assert!(
            !token.is_cancelled(),
            "the turn's own compaction starts with a fresh token"
        );
        drop(scope);
        // The turn stores its prompt; then the stuck apply reaches its commit.
        let chat = &actor.chat_state_handle;
        chat.push_user_message(ConversationItem::user("I am back"));
        release.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Cancelled);
        let conversation = chat.get_conversation().await;
        assert!(!is_compacted(&conversation), "the late commit was refused");
        assert_eq!(conversation.len(), history(OVER_MIN_CHARS).len() + 1);
        assert_eq!(
            conversation
                .last()
                .map(ConversationItem::text_content)
                .as_deref(),
            Some("I am back")
        );
        assert!(
            !actor.compaction.cancel.is_held(),
            "no scope is left counted"
        );
        assert!(!actor.compaction.is_suppressed());
        assert!(!actor.compaction.idle.disabled_for_session.get());
        assert!(!shows_a_failure(
            &fuigo_updates(&actor, &mut observed).await
        ));
    })
    .await;
}

/// Closing the session (the Shutdown arm calls `close_idle_compaction`) cancels a running apply, and no
/// attempt starts after it.
#[tokio::test(flavor = "current_thread")]
async fn session_close_cancels_the_idle_apply() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let mut pass2 = held_summary(&server, "idle pass-2 held");
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass2.wait_blocked())
            .await
            .unwrap();
        actor.close_idle_compaction();
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle)
            .await
            .expect("the apply stops at the close")
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Cancelled);
        assert!(!actor.idle_compaction_allowed());
        let sent = compaction_requests(&server).len();
        assert_eq!(
            actor.idle_compact().await,
            IdleCompactOutcome::Skipped("skipped_closed")
        );
        assert_eq!(compaction_requests(&server).len(), sent);
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
        pass2.release();
    })
    .await;
}

/// A turn that starts during pass-1 stops the second pass, also when it has already ended by then.
#[tokio::test(flavor = "current_thread")]
async fn a_turn_that_started_and_ended_during_pass1_stops_the_second_pass() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let mut pass1 = held_summary(&server, "idle pass-1 held");
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass1.wait_blocked())
            .await
            .unwrap();
        start_turn(&actor).await;
        end_turn(&actor).await;
        assert!(
            !actor.idle_session_busy().await,
            "the session is idle again"
        );
        pass1.release();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Skipped("skipped_turn_started"));
        assert_eq!(compaction_requests(&server).len(), 1, "no pass-2");
        assert!(actor.compaction.prefire.has_cache(), "NOTE1 kept");
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
    })
    .await;
}

/// The parked state is checked again before each model call and the commit: a park during pass-1 stops
/// the second pass.
#[tokio::test(flavor = "current_thread")]
async fn a_park_during_pass1_skips_the_second_pass() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let mut pass1 = held_summary(&server, "idle pass-1 held");
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(5), pass1.wait_blocked())
            .await
            .unwrap();
        let id = actor.session_info.id.0.to_string();
        let op = crate::session::quiesce::begin_park(&id, crate::session::quiesce::ParkMode::Hold)
            .expect("the session parks");
        assert!(crate::session::quiesce::complete_park(&id, op));
        pass1.release();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        crate::session::quiesce::unpark(&id);
        assert_eq!(outcome, IdleCompactOutcome::Skipped("skipped_parked"));
        assert_eq!(compaction_requests(&server).len(), 1, "no pass-2");
        assert!(!actor.compaction.idle.disabled_for_session.get());
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
    })
    .await;
}

/// REVIEW-2 item 12: a failed idle attempt is no compaction: the count does not move (it moves after a commit, see
/// idle_apply_counts_as_a_compaction).
#[tokio::test(flavor = "current_thread")]
async fn a_failed_idle_attempt_does_not_count_as_a_compaction() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let count = || {
            actor
                .compaction
                .count
                .load(std::sync::atomic::Ordering::Relaxed)
        };
        let before = count();
        let signals = signal_compactions(&actor).await;
        let refused = server.expect_response(
            "pass-2 refused",
            InferenceRequestMatcher::auxiliary(InferenceEndpoint::ChatCompletions),
            ScriptedResponse::json(
                400,
                serde_json::json!({"error": {"message": "invalid request"}}),
            ),
        );
        assert_eq!(actor.idle_compact().await, IdleCompactOutcome::Failed);
        refused.assert_satisfied();
        assert_eq!(count(), before, "nothing was committed");
        assert_eq!(
            signal_compactions(&actor).await,
            signals,
            "the session signals do not count it either"
        );
    })
    .await;
}

/// REVIEW-2 item 10: an idle apply waiting in the sampler's park wait gives way to its token, so the returning user's
/// turn start does not sit out the bound.
#[tokio::test(flavor = "current_thread")]
async fn a_turn_start_does_not_wait_on_the_idle_sampler_park_wait() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let (reached_tx, reached) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        actor
            .compaction
            .idle
            .hold_before_sampler
            .replace(Some((reached_tx, release_rx)));
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .unwrap()
            .unwrap();
        // The session parks after the apply's last step check: its sampler setup now waits for the unpark.
        let id = actor.session_info.id.0.to_string();
        let op = crate::session::quiesce::begin_park(&id, crate::session::quiesce::ParkMode::Hold)
            .expect("the session parks");
        assert!(crate::session::quiesce::complete_park(&id, op));
        release.send(()).unwrap();
        tokio::task::yield_now().await;
        let sent = compaction_requests(&server).len();
        let started = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(5), start_turn(&actor))
            .await
            .unwrap();
        let waited = started.elapsed();
        let outcome = tokio::time::timeout(Duration::from_secs(5), idle)
            .await
            .map(|joined| joined.unwrap());
        crate::session::quiesce::unpark(&id);
        assert!(
            waited < super::IDLE_APPLY_UNWIND_BOUND,
            "the turn start did not sit out the bound: {waited:?}"
        );
        assert_eq!(outcome.ok(), Some(IdleCompactOutcome::Cancelled));
        assert_eq!(
            compaction_requests(&server).len(),
            sent,
            "no pass-2 request"
        );
    })
    .await;
}

/// One prompt (`text` at `prompt_index`) or one answer, as `updates.jsonl` stores it.
fn stored_update(text: &str, prompt_index: Option<usize>) -> Vec<u8> {
    use agent_client_protocol as acp;
    let chunk = acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
        text.to_string(),
    )));
    let update = match prompt_index {
        Some(at) => acp::SessionUpdate::UserMessageChunk(
            chunk.meta(
                serde_json::json!({ "promptIndex": at })
                    .as_object()
                    .cloned(),
            ),
        ),
        None => acp::SessionUpdate::AgentMessageChunk(chunk),
    };
    let update = crate::session::storage::SessionUpdate::Acp(Box::new(
        acp::SessionNotification::new(acp::SessionId::new("s"), update),
    ));
    let mut line = serde_json::to_vec(
        &crate::session::storage::SessionUpdateEnvelope::from_update(&update).unwrap(),
    )
    .unwrap();
    line.push(b'\n');
    line
}

/// Everything a rewind flow test needs: three prompts stored as a session stores them, files edited by prompt 1 and
/// created by prompt 2, the live history behind them, and the history the rewind to prompt 1 must leave.
struct RewindFlow {
    actor: Arc<SessionActor>,
    server: MockInferenceServer,
    root: std::path::PathBuf,
    expected: Vec<ConversationItem>,
    _project: tempfile::TempDir,
    _observed: mpsc::UnboundedReceiver<PersistenceMsg>,
    _fixture: mpsc::UnboundedReceiver<PersistenceMsg>,
}

/// With `tool_call`, prompt 0's answer is preceded by a tool call and its result: the live history keeps them, a replay
/// of `updates.jsonl` does not.
#[allow(
    clippy::disallowed_methods,
    reason = "test code: the transcript and the project files are written into a test FUIGO_HOME and a test-owned temp dir; no product session writer runs there"
)]
async fn rewind_flow(tool_call: bool) -> RewindFlow {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().to_path_buf();
    let (observed_tx, observed) = mpsc::unbounded_channel();
    let fs_root = root.clone();
    // Built at the size of the history set below: a replaced history's estimate never exceeds the one before.
    let (actor, server, fixture) = idle_actor_with(OVER_MIN_CHARS, move |actor, _| {
        actor.tool_context.fs = fuigo_workspace::file_system::AsyncFsWrapper::new(Arc::new(
            fuigo_workspace::file_system::LocalFs::new(fs_root),
        ));
        let session_dir = crate::session::persistence::session_dir(&actor.session_info);
        std::fs::create_dir_all(&session_dir).unwrap();
        actor.notifications.persistence_tx =
            crate::session::persistence::compaction_fixture_persistence_in(
                observed_tx,
                session_dir,
                actor.session_info.clone(),
                None,
            );
    })
    .await;
    // Three prompts, the first answered at length, stored as a session stores them; the live history is that
    // transcript behind the session's head.
    // The fixture has created the session before the transcript is written into it.
    await_fixture_observations(&actor).await;
    let session_dir = crate::session::persistence::session_dir(&actor.session_info);
    let updates = session_dir.join("updates.jsonl");
    let mut transcript = Vec::new();
    for (at, (prompt, answer)) in [
        ("P0", "x".repeat(OVER_MIN_CHARS)),
        ("P1", "R1".to_string()),
        ("P2", "R2".to_string()),
    ]
    .into_iter()
    .enumerate()
    {
        transcript.extend(stored_update(prompt, Some(at)));
        // In chunks, as a streamed answer is stored; replay joins them into one answer.
        for chunk in answer.as_bytes().chunks(100_000) {
            transcript.extend(stored_update(std::str::from_utf8(chunk).unwrap(), None));
        }
    }
    std::fs::write(&updates, transcript).unwrap();
    let replayed =
        crate::session::helpers::replay::replay_to_prompt(&updates, &session_dir, 3).unwrap();
    let mut live = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("UI0"),
    ];
    live.extend(replayed.conversation);
    if tool_call {
        let answer = live
            .iter()
            .position(|item| item.text_content().len() == OVER_MIN_CHARS)
            .expect("the long answer is in the history");
        live.splice(
            answer..answer,
            [
                ConversationItem::assistant_tool_calls(vec![fuigo_sampling_types::ToolCall {
                    id: "call_0".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }]),
                ConversationItem::tool_result("call_0", "a small file"),
            ],
        );
    }
    assert!(
        live.iter()
            .any(|item| item.text_content().len() == OVER_MIN_CHARS),
        "premise: the long answer is in the history"
    );
    let chat = &actor.chat_state_handle;
    chat.replace_conversation(live.clone());
    let mut snap = chat.snapshot().await.unwrap();
    snap.prompt_index = 3;
    snap.prompt_texts = vec!["P0".into(), "P1".into(), "P2".into()];
    snap.last_compaction_prompt_index = None;
    chat.restore_snapshot(snap);
    // Prompt 1 edited a file and prompt 2 created one.
    std::fs::write(root.join("edited.txt"), "after prompt 1").unwrap();
    std::fs::write(root.join("created.txt"), "created by prompt 2").unwrap();
    let tracker = &actor.file_state_tracker;
    tracker
        .add_before_snapshot_for_prompt(
            1,
            &root.join("edited.txt"),
            &root,
            Some("before prompt 1".into()),
        )
        .await;
    tracker
        .add_before_snapshot_for_prompt(2, &root.join("created.txt"), &root, None)
        .await;
    seed_note1(&actor).await;
    // The rewind without anything else going on: the history cut before prompt 1, no compaction marker.
    let expected = live[..conversation_truncate_for_prompt(&live, 1)].to_vec();
    RewindFlow {
        actor,
        server,
        root,
        expected,
        _project: project,
        _observed: observed,
        _fixture: fixture,
    }
}

/// The rewind stops at the test hook between its plan and its write; `reached` fires there, `release` lets it go on.
fn hold_rewind_before_write(
    actor: &SessionActor,
) -> (
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (reached_tx, reached) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    actor
        .compaction
        .idle
        .hold_rewind_before_write
        .replace(Some((reached_tx, release_rx)));
    (reached, release)
}

fn spawn_rewind(
    actor: &Arc<SessionActor>,
    target_prompt_index: usize,
    mode: crate::session::RewindMode,
) -> tokio::task::JoinHandle<anyhow::Result<crate::session::RewindResponse>> {
    tokio::task::spawn_local({
        let actor = Arc::clone(actor);
        async move {
            actor
                .handle_rewind_approving_all(crate::session::RewindRequest {
                    approved_conflicts: None,
                    keep_conflicts: vec![],
                    target_prompt_index,
                    force: true,
                    mode,
                })
                .await
        }
    })
}

/// What an idle commit leaves, landed through the chat-state handle: the history replaced by a summary, with the marker.
async fn land_commit(chat: &fuigo_chat_state::ChatStateHandle) {
    chat.replace_conversation_for_compaction(vec![
        ConversationItem::system("sys"),
        ConversationItem::user("UI0"),
        ConversationItem::user("a summary of prompts 0 to 2"),
    ]);
    chat.record_compaction_at(3);
    assert!(
        is_compacted(&chat.get_conversation().await),
        "premise: the commit landed"
    );
}

/// A rewind replaces the conversation: a NOTE1 summarizing the discarded branch is dropped, so a replayed branch whose
/// prefix reads the same can never be compacted with it.
#[tokio::test(flavor = "current_thread")]
async fn a_conversation_rewind_drops_the_cached_note1() {
    with_compaction_test(async {
        let flow = rewind_flow(false).await;
        let actor = &flow.actor;
        assert!(
            actor.compaction.prefire.has_cache(),
            "premise: NOTE1 cached"
        );
        let response = tokio::time::timeout(
            Duration::from_secs(10),
            spawn_rewind(actor, 1, crate::session::RewindMode::All),
        )
        .await
        .expect("the rewind ends")
        .unwrap()
        .unwrap();
        assert!(response.success, "{response:?}");
        assert!(!actor.compaction.prefire.has_cache());
    })
    .await;
}

/// REVIEW-2 (9): a compaction commit that lands between the snapshot a rewind planned from and the rewind's write (held
/// there by the test hook) does not change what the rewind leaves: the write is refused, planned again from a new
/// snapshot, and files, conversation, prompt index and compaction marker equal the rewind without it. An idle attempt
/// cannot be the one that lands it any more (the rewind holds idle work off, see the next test), so the commit is
/// landed through the chat-state handle, as the idle commit does.
#[tokio::test(flavor = "current_thread")]
async fn a_commit_between_the_rewind_plan_and_its_write_leaves_the_rewind_unchanged() {
    with_compaction_test(async {
        let flow = rewind_flow(false).await;
        let (actor, root, chat) = (&flow.actor, &flow.root, &flow.actor.chat_state_handle);
        let (reached, release) = hold_rewind_before_write(actor);
        let rewind = spawn_rewind(actor, 1, crate::session::RewindMode::All);
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .expect("the rewind reaches its write")
            .unwrap();
        land_commit(chat).await;
        release.send(()).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(10), rewind)
            .await
            .expect("the rewind ends")
            .unwrap()
            .unwrap();
        assert!(response.success, "{response:?}");
        let after = chat.snapshot().await.unwrap();
        assert_eq!(
            serde_json::to_value(&after.conversation).unwrap(),
            serde_json::to_value(&flow.expected).unwrap(),
            "the conversation of the rewind without the commit"
        );
        assert_eq!(after.prompt_index, 1);
        assert_eq!(after.prompt_texts, ["P0"]);
        assert_eq!(
            after.last_compaction_prompt_index, None,
            "no summary is left in it"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("edited.txt")).unwrap(),
            "before prompt 1"
        );
        assert!(!root.join("created.txt").exists());
    })
    .await;
}

/// REVIEW-2 (9), history with a tool call: a replay of `updates.jsonl` skips tool calls, so when a commit lands under
/// the rewind the new plan differs from the first one. The rewind says so (incomplete, the conversation was not
/// rewound), leaves the history as the commit made it, and the same rewind run again works. Only a commit that sets the
/// compaction marker gets here; idle compaction no longer can (the next test).
#[tokio::test(flavor = "current_thread")]
async fn a_rewind_with_a_tool_call_in_the_history_reports_a_commit_under_it_and_works_when_run_again()
 {
    with_compaction_test(async {
        let flow = rewind_flow(true).await;
        let (actor, root, chat) = (&flow.actor, &flow.root, &flow.actor.chat_state_handle);
        let (reached, release) = hold_rewind_before_write(actor);
        let rewind = spawn_rewind(actor, 1, crate::session::RewindMode::All);
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .expect("the rewind reaches its write")
            .unwrap();
        land_commit(chat).await;
        release.send(()).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(10), rewind)
            .await
            .expect("the rewind ends")
            .unwrap()
            .unwrap();
        assert!(!response.success, "{response:?}");
        let error = response.error.clone().unwrap_or_default();
        assert!(
            error.contains("is incomplete")
                && error.contains("the conversation changed while the rewind ran")
                && error.contains("run the same rewind again"),
            "the user is told what happened: {error}"
        );
        let after = chat.snapshot().await.unwrap();
        assert!(is_compacted(&after.conversation), "the commit stays");
        assert_eq!(after.prompt_index, 3, "the conversation was not rewound");
        assert_eq!(after.last_compaction_prompt_index, Some(3));
        // The files were reverted before the conversation write refused; their saved contents are kept.
        assert_eq!(
            std::fs::read_to_string(root.join("edited.txt")).unwrap(),
            "before prompt 1"
        );

        let again = tokio::time::timeout(
            Duration::from_secs(10),
            spawn_rewind(actor, 1, crate::session::RewindMode::All),
        )
        .await
        .expect("the second rewind ends")
        .unwrap()
        .unwrap();
        assert!(again.success, "{again:?}");
        let after = chat.snapshot().await.unwrap();
        assert!(!is_compacted(&after.conversation));
        assert_eq!(after.prompt_index, 1);
        assert_eq!(after.prompt_texts, ["P0"]);
        assert_eq!(after.last_compaction_prompt_index, None);
        assert!(!root.join("created.txt").exists());
    })
    .await;
}

/// R-436 note 1: a rewind holds idle work off for its whole duration. The idle timer firing between its plan and its
/// write (the production attempt, not a stand-in) pays for nothing and commits nothing; the history is the rewind's.
/// The hold ends when the rewind ends, whether it goes through, is refused or is dropped.
#[tokio::test(flavor = "current_thread")]
async fn a_rewind_holds_idle_work_off_until_it_ends_however_it_ends() {
    with_compaction_test(async {
        let flow = rewind_flow(true).await;
        let (actor, server, chat) = (&flow.actor, &flow.server, &flow.actor.chat_state_handle);
        let idle = &actor.compaction.idle;
        let (reached, release) = hold_rewind_before_write(actor);
        let rewind = spawn_rewind(actor, 1, crate::session::RewindMode::All);
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .expect("the rewind reaches its write")
            .unwrap();
        assert_eq!(idle.user_holds.get(), 1, "held while the rewind runs");
        let sent = compaction_requests(server).len();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(10), actor.idle_compact())
                .await
                .unwrap(),
            IdleCompactOutcome::Skipped("skipped_user_action")
        );
        assert_eq!(compaction_requests(server).len(), sent, "nothing is paid");
        assert!(!is_compacted(&chat.get_conversation().await));
        release.send(()).unwrap();
        let response = tokio::time::timeout(Duration::from_secs(10), rewind)
            .await
            .expect("the rewind ends")
            .unwrap()
            .unwrap();
        assert!(response.success, "{response:?}");
        let after = chat.snapshot().await.unwrap();
        assert_eq!(
            serde_json::to_value(&after.conversation).unwrap(),
            serde_json::to_value(&flow.expected).unwrap(),
            "the tool call stays: nothing but the rewind wrote the history"
        );
        assert_eq!(idle.user_holds.get(), 0, "released when it went through");

        // Refused: a target the history does not have.
        let refused = actor
            .handle_rewind_approving_all(crate::session::RewindRequest {
                approved_conflicts: None,
                keep_conflicts: vec![],
                target_prompt_index: 99,
                force: true,
                mode: crate::session::RewindMode::All,
            })
            .await
            .unwrap();
        assert!(!refused.success);
        assert_eq!(idle.user_holds.get(), 0, "released when it was refused");

        // Dropped: the rewind's task is aborted while it waits at the hook.
        let (reached, _release) = hold_rewind_before_write(actor);
        let dropped = spawn_rewind(actor, 0, crate::session::RewindMode::ConversationOnly);
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .expect("the second rewind reaches its write")
            .unwrap();
        assert_eq!(idle.user_holds.get(), 1, "held while it waits");
        dropped.abort();
        let _ = dropped.await;
        assert_eq!(idle.user_holds.get(), 0, "released when it was dropped");
    })
    .await;
}

/// R-436 note 6: the real mode-change handler holds idle work off. A running apply, parked at its commit, is cancelled
/// by it and commits nothing; without the hold the apply goes on to commit. A cancelled attempt is no compaction.
#[tokio::test(flavor = "current_thread")]
async fn a_mode_change_cancels_a_running_idle_apply() {
    with_compaction_test(async {
        let (actor, _server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let before = signal_compactions(&actor).await;
        let (reached, release) = hold_before_commit(&actor);
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .unwrap()
            .unwrap();
        let mode = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move {
                actor
                    .handle_session_mode(agent_client_protocol::SessionModeId::new("plan"))
                    .await
            }
        });
        tokio::task::yield_now().await;
        release.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), mode)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Cancelled);
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
        assert_eq!(actor.compaction.idle.user_holds.get(), 0);
        assert_eq!(
            signal_compactions(&actor).await,
            before,
            "a cancelled attempt is no compaction"
        );
    })
    .await;
}

/// R-436 note 2: the folder-trust delivery runs before the turn is promoted, so before its start cancels idle work. It
/// holds idle work off itself: a running apply, parked at its commit, is cancelled and commits nothing.
#[tokio::test(flavor = "current_thread")]
async fn the_folder_trust_delivery_cancels_a_running_idle_apply() {
    with_compaction_test(async {
        let (actor, _server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        crate::agent::folder_trust::record_for_test(
            std::path::Path::new(&actor.session_info.cwd),
            true,
        );
        let (reached, release) = hold_before_commit(&actor);
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .unwrap()
            .unwrap();
        let delivery = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.apply_folder_trust_grant().await }
        });
        // Released once the delivery's hold has cancelled the apply (without a hold nothing cancels it: the wait ends).
        let token = actor.idle_attempt_token().expect("the apply runs");
        let _ = tokio::time::timeout(Duration::from_secs(3), token.cancelled()).await;
        release.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), delivery)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Cancelled);
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
        assert_eq!(actor.compaction.idle.user_holds.get(), 0);
    })
    .await;
}

/// R-436 note 3: a turn that starts while the attempt waits at its busy check (here: for the state lock, as the token
/// refresh after it would) is counted, so pass one is not paid beside it.
#[tokio::test(flavor = "current_thread")]
async fn a_turn_starting_before_the_busy_check_ends_stops_pass_one_before_it_is_paid() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        let state = actor.state.lock().await;
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(5), start_turn(&actor))
            .await
            .unwrap();
        drop(state);
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Skipped("skipped_turn_started"));
        assert_eq!(
            compaction_requests(&server).len(),
            0,
            "pass one was not paid"
        );
    })
    .await;
}

async fn signal_compactions(actor: &SessionActor) -> u32 {
    actor
        .feedback_manager
        .signals_handle()
        .snapshot()
        .await
        .expect("the signals actor runs")
        .compaction_count
}

/// REVIEW-2 (9c): a model, mode or agent change reads the history and writes it back outside a turn, under
/// `hold_idle_work` (the call each of those handlers starts with). It cancels a running apply, whose commit is refused, and
/// while it is held an attempt makes no model call; one that began during the hold stops at its next step after it.
#[tokio::test(flavor = "current_thread")]
async fn a_user_action_that_rewrites_the_history_holds_idle_work_off() {
    with_compaction_test(async {
        let (actor, server, _observed) = idle_actor(OVER_MIN_CHARS).await;
        seed_note1(&actor).await;
        let (reached, release) = hold_before_commit(&actor);
        let idle = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move { actor.idle_compact().await }
        });
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .unwrap()
            .unwrap();
        let hold = tokio::task::spawn_local({
            let actor = Arc::clone(&actor);
            async move {
                let _hold = actor.hold_idle_work().await;
                // Within the hold: a new attempt pays for nothing.
                let sent = compaction_requests(&server).len();
                let outcome = actor.idle_compact().await;
                (outcome, compaction_requests(&server).len() - sent)
            }
        });
        tokio::task::yield_now().await;
        release.send(()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(10), idle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, IdleCompactOutcome::Cancelled);
        let (held, paid) = tokio::time::timeout(Duration::from_secs(10), hold)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(held, IdleCompactOutcome::Skipped("skipped_user_action"));
        assert_eq!(paid, 0);
        assert!(!is_compacted(
            &actor.chat_state_handle.get_conversation().await
        ));
        assert_eq!(actor.compaction.idle.user_holds.get(), 0);
        assert!(!actor.compaction.idle.disabled_for_session.get());
    })
    .await;
}
