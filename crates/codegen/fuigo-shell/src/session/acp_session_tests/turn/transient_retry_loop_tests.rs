//! Coverage of the turn loop's transient-retry arm: resubmit until success, exhaustion, the kill switch.
//! Elapsed time on the paused clock pins the backoff.

use super::rate_limit_backoff_tests::{
    CapturedRetries, SessionKind, actor_under_test, pump_local_tasks,
};
use super::*;
use fuigo_test_support::{MockInferenceServer, MockModelEntry, ScriptedResponse};
use std::time::Duration;

/// The turn future needs a session-sized stack (spawn.rs: 8 MiB); default test stacks overflow.
pub(super) fn on_session_stack(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(test)
        .expect("spawn test thread")
        .join()
        .expect("test thread panicked");
}

pub(super) fn run_paused<F: std::future::Future>(fut: impl FnOnce() -> F) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("test runtime");
    let local = tokio::task::LocalSet::new();
    rt.block_on(local.run_until(async move {
        fut().await;
    }));
}

/// No sampler-internal retries: request counts map 1:1 to submissions.
fn sampler_surfaces_5xx() -> fuigo_sampler::RetryPolicy {
    fuigo_sampler::RetryPolicy {
        max_retries: 0,
        ..Default::default()
    }
}

fn overloaded_503() -> ScriptedResponse {
    ScriptedResponse::text(503, "upstream overloaded")
}

fn retrying_events(retries: &CapturedRetries) -> Vec<(u32, u32, String)> {
    use crate::extensions::notification::RetryState;
    retries
        .lock()
        .unwrap()
        .iter()
        .filter_map(|rs| match rs {
            RetryState::Retrying {
                attempt,
                max_retries,
                reason,
                error_type: _,
                ..
            } => Some((*attempt, *max_retries, reason.clone())),
            _ => None,
        })
        .collect()
}

async fn run_turn(
    server: &MockInferenceServer,
    enabled: bool,
) -> (
    Result<TurnOutcome, agent_client_protocol::Error>,
    CapturedRetries,
    Duration,
    usize,
) {
    let (actor, retries) =
        actor_under_test(server, SessionKind::Main, sampler_surfaces_5xx(), enabled).await;
    // Drive the real turn loop; the request is built inside it.
    let requests_before = server.request_count();
    let started = tokio::time::Instant::now();
    let outcome = tokio::time::timeout(
        Duration::from_secs(300),
        actor.process_conversation_turn_with_recovery(
            "req-transient-loop-test",
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
        ),
    )
    .await
    .expect("turn must finish within timeout");
    pump_local_tasks().await;
    let elapsed = started.elapsed();
    let submissions = usize::try_from(server.request_count() - requests_before)
        .expect("request delta fits usize");
    (outcome, retries, elapsed, submissions)
}

#[test]
fn transient_5xx_resubmits_until_success() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response("/v1/responses", overloaded_503());
            server.enqueue_response("/v1/responses", overloaded_503());
            // Once the queue drains, the mock serves its default success response

            let (outcome, retries, elapsed, submissions) = run_turn(&server, true).await;

            assert!(
                outcome.is_ok(),
                "two 503s then success must complete the turn: {:?}",
                outcome.as_ref().map(|_| "TurnOutcome").err()
            );
            assert_eq!(submissions, 3, "original + two resubmits");
            assert!(
                // Jitter floor: (2+10)*0.8 = 9.6s.
                elapsed >= Duration::from_millis(9_600),
                "the 2s + 10s backoff must actually be slept (virtual): {elapsed:?}"
            );
            let retrying = retrying_events(&retries);
            assert_eq!(
                retrying,
                vec![
                    (1, 3, "Server error; retrying request".to_string()),
                    (2, 3, "Server error; retrying request".to_string()),
                ],
                "attempt numbering is post-increment and the cause maps 5xx -> Server error"
            );
        })
    });
}

// Round 1 borrows model-x's known window from another endpoint, vetoes the 502 retry,
// and enters overflow recovery instead of emitting the server-error retry asserted below.
#[test]
fn fluxfit2_request_building_keeps_endpoint_collision_502_an_outage() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    on_session_stack(|| {
        let _home = fuigo_test_support::FuigoHome::new();
        run_paused(|| async {
            use super::rate_limit_backoff_tests::{drain_gateway, drain_persistence};
            use super::support::create_test_actor_ex;
            use crate::agent::config::{Config, ModelEntry};
            use std::sync::Arc;

            const FLUX: &str = "http://api.fluxrouter.ai/v1";
            let server =
                MockInferenceServer::start_with_models(vec![MockModelEntry::new("model-x")])
                    .await
                    .unwrap();
            server.enqueue_response("/v1/responses", ScriptedResponse::text(502, "Bad Gateway"));
            let _proxies: Vec<_> = ["HTTP_PROXY", "http_proxy"]
                .map(|key| fuigo_test_support::EnvGuard::set(key, server.origin()))
                .into();
            let _no_proxy: Vec<_> = ["NO_PROXY", "no_proxy", "ALL_PROXY", "all_proxy"]
                .map(fuigo_test_support::EnvGuard::unset)
                .into();

            let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
            let retries = drain_gateway(gateway_rx);
            let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
            drain_persistence(persistence_rx);
            // A dropped session queue sends the retry notice straight to the gateway, as `actor_under_test` does;
            // a held, unpumped one swallows it.
            let (mut actor, _) =
                create_test_actor_ex(0, 200_000, 100, gateway_tx, persistence_tx).await;
            let mut config = Config::default();
            config.endpoints.fuigo_api_base_url = FLUX.to_string();
            let mut known = ModelEntry::fallback("model-x", &config.endpoints);
            known.info.base_url = "https://elsewhere.invalid/v1".to_string();
            known.info.context_window = std::num::NonZeroU64::new(400_000).unwrap();
            known.info.window_unknown = false;
            let mut unknown = ModelEntry::fallback("model-x", &config.endpoints);
            unknown.info.window_unknown = true;
            actor.models_manager = crate::agent::models::ModelsManager::new(
                None,
                [
                    ("model-x".to_string(), known),
                    ("via-flux".to_string(), unknown),
                ]
                .into_iter()
                .collect(),
                agent_client_protocol::ModelId::new("via-flux"),
                Arc::new(crate::auth::AuthManager::new(
                    _home.path(),
                    crate::auth::FuigoComConfig::default(),
                )),
                config,
            );
            let mut cfg = actor.chat_state_handle.get_sampling_config().await.unwrap();
            cfg.base_url = FLUX.to_string();
            cfg.model = "model-x".to_string();
            cfg.api_backend = fuigo_sampling_types::ApiBackend::Responses;
            cfg.max_retries = Some(0);
            actor.chat_state_handle.update_sampling_config(cfg);
            actor.max_retries = 0;
            actor.transient_retry_enabled = true;
            // Hold automatic compaction off so the oversized request reaches the sampler.
            actor.compaction.auto_compact_suppressed.store(
                crate::session::compaction_config::SUPPRESS_STICKY,
                std::sync::atomic::Ordering::Relaxed,
            );
            actor.chat_state_handle.replace_conversation(vec![
                fuigo_sampling_types::ConversationItem::user("word ".repeat(170_000)),
            ]);
            let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
            actor.sampler_handle = fuigo_sampler::SamplerActor::spawn(
                fuigo_sampler::SamplerConfig {
                    base_url: FLUX.to_string(),
                    model: "model-x".to_string(),
                    api_backend: fuigo_sampler::ApiBackend::Responses,
                    ..Default::default()
                },
                sampler_surfaces_5xx(),
                event_tx,
            );
            let actor = Arc::new(actor);
            let drainer = actor.clone();
            tokio::task::spawn_local(async move {
                while let Some(event) = event_rx.recv().await {
                    drainer.handle_sampling_event(event).await;
                }
            });
            let built = super::rate_limit_backoff_tests::conversation_request(&actor).await;
            assert_eq!(built.model.as_deref(), Some("model-x"));
            assert!(
                fuigo_chat_state::estimate_request_tokens(&built.items, &built.tools) > 200_000
            );

            let outcome = tokio::time::timeout(
                Duration::from_secs(300),
                actor.process_conversation_turn_with_recovery(
                    "req-fluxfit2-collision",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                ),
            )
            .await
            .expect("turn finishes");
            pump_local_tasks().await;
            assert!(outcome.is_ok(), "{:?}", outcome.err());
            assert_eq!(server.request_count_for("/v1/responses"), 2);
            assert_eq!(
                retrying_events(&retries),
                vec![(1, 3, "Server error; retrying request".to_string())]
            );
            let bodies = server.request_bodies();
            assert_eq!(
                bodies[0]["input"], bodies[1]["input"],
                "the outage keeps history whole"
            );
            assert_eq!(bodies[0]["model"], "model-x");
            assert_eq!(
                actor
                    .chat_state_handle
                    .get_sampling_config()
                    .await
                    .unwrap()
                    .context_window
                    .get(),
                200_000,
                "the unknown route keeps its working default"
            );
        })
    });
}

#[test]
fn transient_5xx_exhausts_to_the_original_terminal() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for _ in 0..4 {
                server.enqueue_response("/v1/responses", overloaded_503());
            }

            let (outcome, retries, elapsed, submissions) = run_turn(&server, true).await;

            assert!(
                outcome.is_err(),
                "a 5xx past the retry budget must surface the original terminal"
            );
            assert_eq!(submissions, 4, "original + full 3-resubmit budget");
            // Jitter floor: each rung sleeps at least 80% of its base, (2+10+30)*0.8 = 33.6s
            assert!(
                elapsed >= Duration::from_millis(33_600),
                "the whole jittered 2s/10s/30s ladder must be slept before terminal: {elapsed:?}"
            );
            assert_eq!(
                retrying_events(&retries).len(),
                3,
                "exactly one Retrying per resubmit, none for the terminal attempt"
            );
            // The terminal must be the legacy internal error, not a new error shape
            if let Err(err) = outcome {
                assert_eq!(
                    err.code,
                    agent_client_protocol::Error::internal_error().code,
                    "exhaustion surfaces the original internal-error terminal"
                );
            }
        })
    });
}

#[test]
fn kill_switch_off_fails_on_first_transient() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response("/v1/responses", overloaded_503());

            let (outcome, retries, elapsed, submissions) = run_turn(&server, false).await;

            assert!(outcome.is_err(), "switch off: first 503 is terminal");
            assert_eq!(submissions, 1, "no resubmits");
            assert!(
                retrying_events(&retries).is_empty(),
                "no Retrying notifications from the disabled arm"
            );
            // No elapsed upper bound: auto-advance jumps virtual time on any unrelated timer, so only lower bounds are meaningful here
            let _ = elapsed;
        })
    });
}

// Not covered here: IdleTimeout through the loop
// The sampler's stall detection is I/O-time based, so it cannot fire under the paused clock
// Eligibility for the kind is pinned at the handler level instead

/// The cumulative budget is prompt-scoped: turn-loop re-entries must share one 10-resubmit budget, not get a fresh 3 per entry.
/// Auto-recovery re-enters this way, calling `process_conversation_turn_with_recovery` repeatedly without a new prompt.
/// Entries submit 4+4+4+2+1 = 15 times; a counter that reset per loop entry would make it 20.
#[test]
fn prompt_budget_spans_turn_loop_reentries() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for _ in 0..20 {
                server.enqueue_response("/v1/responses", overloaded_503());
            }

            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Main, sampler_surfaces_5xx(), true).await;
            let requests_before = server.request_count();
            for entry in 0..5 {
                let outcome = tokio::time::timeout(
                    Duration::from_secs(600),
                    actor.process_conversation_turn_with_recovery(
                        &format!("req-reentry-{entry}"),
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                    ),
                )
                .await
                .expect("entry must finish within timeout");
                assert!(outcome.is_err(), "every 503-fed entry must stay terminal");
            }
            pump_local_tasks().await;

            let submissions = server.request_count() - requests_before;
            assert_eq!(
                submissions, 15,
                "5 re-entries share one 10-resubmit prompt budget \
                 (4+4+4+2+1); 20 means the counter regressed to a loop-local"
            );
        })
    });
}

/// Moves the clock past the resend window once, when the client is sent the first notification naming `marker`.
fn drain_and_age(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
    marker: &'static str,
) -> Arc<std::sync::atomic::AtomicBool> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let aged = Arc::new(AtomicBool::new(false));
    let flag = aged.clone();
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            let (text, ack) = match msg {
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => (
                    serde_json::to_string(&args.request).unwrap_or_default(),
                    Some(args.response_tx),
                ),
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args) => {
                    (args.request.params.get().to_owned(), None)
                }
                _ => continue,
            };
            if text.contains(marker) && !flag.swap(true, Ordering::SeqCst) {
                tokio::time::advance(Duration::from_secs(200)).await;
            }
            if let Some(ack) = ack {
                let _ = ack.send(Ok(()));
            }
        }
    });
    aged
}

/// The sampler resends a failure itself, but not once a reply showed output.
fn resending_sampler() -> fuigo_sampler::RetryPolicy {
    fuigo_sampler::RetryPolicy {
        max_retries: 3,
        retry_only_before_output: true,
        ..Default::default()
    }
}

async fn run_aged_turn(server: &MockInferenceServer, marker: &'static str, turn_resubmits: u32) {
    let (actor, aged) = super::rate_limit_backoff_tests::actor_under_test_with_event_pump(
        server,
        SessionKind::Main,
        resending_sampler(),
        true,
        move |rx| drain_and_age(rx, marker),
    )
    .await;
    actor.chat_state_handle.replace_conversation(vec![
        fuigo_sampling_types::ConversationItem::system("system".to_string()),
        fuigo_sampling_types::ConversationItem::user("first question ".repeat(200)),
        fuigo_sampling_types::ConversationItem::assistant("first answer ".repeat(200)),
        fuigo_sampling_types::ConversationItem::user("second question".to_string()),
    ]);
    let outcome = tokio::time::timeout(
        Duration::from_secs(900),
        actor.process_conversation_turn_with_recovery(
            "req-aged-window",
            None,
            None,
            None,
            &mut length_salvage::LengthSalvage::new(None),
        ),
    )
    .await
    .expect("turn must finish");
    assert!(
        aged.load(std::sync::atomic::Ordering::SeqCst),
        "the clock was never moved: no notification named {marker}"
    );
    assert!(outcome.is_ok(), "{:?}", outcome.err());
    assert_eq!(
        actor.transient_retries_prompt_total.get(),
        turn_resubmits,
        "one 503 on the next request is resent by the sampler, not given up as over the window"
    );
}

/// The wait that a compaction took is not held against the compacted request.
#[test]
fn resend_window_starts_again_after_a_compaction() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response(
                "/v1/responses",
                ScriptedResponse::json(
                    400,
                    serde_json::json!({ "error": { "code": "context_length_exceeded",
                        "message": "This model's maximum context length was exceeded" } }),
                ),
            );
            server.enqueue_response(
                "/v1/responses",
                ScriptedResponse::sse(fuigo_test_support::sse::responses_api_script_exact(
                    &format!(
                        "<summary>{}</summary>",
                        "the earlier work went well. ".repeat(100)
                    ),
                    "test",
                )),
            );
            server.enqueue_response("/v1/responses", overloaded_503());
            run_aged_turn(&server, "auto_compact_started", 0).await;
        })
    });
}

/// A long reply that showed output and then broke off does not use up the window of the request that follows.
#[test]
fn resend_window_starts_again_after_a_reply_with_output() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            // Closes without `response.completed`, after its text was shown.
            let cut = || {
                let mut events =
                    fuigo_test_support::sse::responses_api_script_exact("half an answer", "test");
                events.truncate(events.len() - 2);
                ScriptedResponse::sse(events)
            };
            server.enqueue_response("/v1/responses", cut());
            server.enqueue_response("/v1/responses", overloaded_503());
            run_aged_turn(&server, "agent_message_chunk", 1).await;
        })
    });
}

const STEP_PATH: &str = "/v1/responses";
const STEP_IMAGE: &str = "data:image/png;base64,YQ==";

fn capacity_reply(status: u16, seconds: u64) -> ScriptedResponse {
    let mut reply = ScriptedResponse::json(
        status,
        serde_json::json!({"error": {"message": "Model is at capacity"}}),
    );
    reply
        .headers
        .push(("retry-after".into(), seconds.to_string()));
    reply
}

#[test]
fn overload_waits_before_spending_the_last_send() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    on_session_stack(|| {
        let _home = fuigo_test_support::FuigoHome::new();
        run_paused(|| async {
            for photo in [true, false] {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(STEP_PATH, capacity_reply(503, 60));
                let start = tokio::time::Instant::now();
                let result = limited_turn(&server, "2", photo).await;
                assert!(matches!(result, Ok(TurnOutcome::Completed { .. })));
                assert_eq!(server.request_count_for(STEP_PATH), 2);
                assert!(start.elapsed() >= Duration::from_secs(60));
            }
        })
    });
}

#[test]
fn only_uncapped_terminal_turns_wait_past_three_minutes_for_capacity() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    on_session_stack(|| {
        let _home = fuigo_test_support::FuigoHome::new();
        run_paused(|| async {
            use fuigo_test_support::EnvGuard;
            for (mode, expected_sends, waited) in [
                ("terminal", 4, 300),
                ("expired", 4, 320),
                ("hosted", 2, 100),
                ("headless", 2, 100),
                ("step", 2, 100),
                ("configured", 2, 100),
            ] {
                let _step =
                    (mode == "step").then(|| EnvGuard::set("FUIGO_MAX_SENDS_PER_STEP", "8"));
                let _limit =
                    (mode == "configured").then(|| EnvGuard::set("FUIGO_MAX_RETRIES", "15"));
                let server = MockInferenceServer::start().await.unwrap();
                for status in [503, 529] {
                    server.enqueue_response(STEP_PATH, capacity_reply(status, 100));
                }
                if mode == "expired" {
                    let mut stream = ScriptedResponse::sse(vec![
                        fuigo_test_support::SseEvent::data(
                            r#"{"type":"error","error":{"type":"overloaded_error","message":"Busy"}}"#,
                        ),
                    ]);
                    stream.headers.push(("retry-after".into(), "300".into()));
                    server.enqueue_response(STEP_PATH, stream);
                    server.enqueue_response(STEP_PATH, capacity_reply(503, 100));
                } else {
                    server.enqueue_response(STEP_PATH, capacity_reply(500, 100));
                }
                let (actor, retries) =
                    actor_under_test(&server, SessionKind::Main, Default::default(), true).await;
                actor.attach_non_interactive.set(mode == "headless");
                actor.refusal_prompt.lock().unwrap().wait_capped = mode == "hosted";
                let start = tokio::time::Instant::now();
                let result = tokio::time::timeout(
                    Duration::from_secs(600),
                    actor.process_conversation_turn_with_recovery(
                        "capacity",
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                    ),
                )
                .await
                .expect("turn must finish");
                pump_local_tasks().await;
                assert_eq!(result.is_ok(), mode == "terminal", "{mode}");
                assert_eq!(
                    server.request_count_for(STEP_PATH),
                    expected_sends,
                    "{mode}"
                );
                assert_eq!(
                    retrying_events(&retries).len(),
                    expected_sends - 1,
                    "{mode}"
                );
                assert!(start.elapsed() >= Duration::from_secs(waited), "{mode}");
            }
        })
    });
}

async fn limited_turn(
    server: &MockInferenceServer,
    limit: &str,
    photo: bool,
) -> Result<TurnOutcome, agent_client_protocol::Error> {
    limited(server, limit, photo, async |actor| {
        actor
            .process_conversation_turn_with_recovery(
                "step-limit",
                None,
                None,
                None,
                &mut length_salvage::LengthSalvage::new(None),
            )
            .await
    })
    .await
}

async fn limited<T>(
    server: &MockInferenceServer,
    limit: &str,
    photo: bool,
    run: impl AsyncFnOnce(Arc<SessionActor>) -> T,
) -> T {
    use fuigo_sampling_types::ConversationItem;
    let _limit = fuigo_test_support::EnvGuard::set("FUIGO_MAX_SENDS_PER_STEP", limit);
    let _retries = fuigo_test_support::EnvGuard::set("FUIGO_MAX_RETRIES", "2");
    let (gateway, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    super::rate_limit_backoff_tests::drain_gateway(gateway_rx);
    let (persistence, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    super::rate_limit_backoff_tests::drain_persistence(persistence_rx);
    let actor = super::disk_full_tests::actor_with_mock_sampler_configured(
        server,
        &uuid::Uuid::new_v4().to_string(),
        persistence,
        gateway,
        None,
        None,
        |actor| {
            // Exercise a new shell submission for text and an internal sampler retry for photos.
            actor.max_retries = if photo { 2 } else { 0 };
            actor.transient_retry_enabled = true;
        },
    )
    .await;
    let mut query = ConversationItem::user("Continue the review");
    if photo {
        query.add_image(STEP_IMAGE);
    }
    actor.chat_state_handle.replace_conversation(vec![
        ConversationItem::system("Review the work"),
        ConversationItem::user("first question ".repeat(200)),
        ConversationItem::assistant("first answer ".repeat(200)),
        query,
    ]);
    // The paused clock jumps to the next timer while a reply is on the socket; a summary request has none of its own.
    let ticks = tokio::task::spawn_local(async {
        loop {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let result = tokio::time::timeout(Duration::from_secs(300), run(actor)).await;
    ticks.abort();
    result.expect("step did not finish")
}

#[test]
fn retry_bill_keeps_known_cost_and_context_uses_the_answer() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start().await.unwrap();
            for _ in 0..2 {
                server.enqueue_response(
                    STEP_PATH,
                    ScriptedResponse::json(
                        502,
                        serde_json::json!({
                            "error": {"message": "Temporary failure"},
                            "usage": {"input_tokens": 44_995, "output_tokens": 5, "cost_in_usd_ticks": 7}
                        }),
                    ),
                );
            }
            let mut answer = fuigo_test_support::sse::responses_api_script_exact("answer", "test");
            let terminal = &mut answer[2];
            let mut body: serde_json::Value = serde_json::from_str(&terminal.data).unwrap();
            assert_eq!(body["type"], "response.completed");
            body["response"].as_object_mut().unwrap().remove("usage");
            terminal.data = body.to_string();
            server.enqueue_response(STEP_PATH, ScriptedResponse::sse(answer));
            let (actor, _) = actor_under_test(
                &server,
                SessionKind::Main,
                fuigo_sampler::RetryPolicy {
                    max_retries: 3,
                    ..Default::default()
                },
                false,
            )
            .await;

            let result = actor
                .process_conversation_turn_with_recovery(
                    "retry-bill",
                    None,
                    None,
                    None,
                    &mut length_salvage::LengthSalvage::new(None),
                )
                .await;
            assert!(matches!(result, Ok(TurnOutcome::Completed { .. })));
            let bill = actor
                .chat_state_handle
                .try_get_session_usage()
                .await
                .unwrap()
                .totals;
            assert_eq!(bill.total_tokens(), 90_000);
            assert_eq!(bill.cost_usd_ticks, Some(14));
            assert!(bill.cost_is_partial());
            let reported = actor.chat_state_handle.get_total_tokens().await;
            let estimated = actor.chat_state_handle.get_estimated_total_tokens().await;
            assert!(
                reported < 90_000,
                "failed requests must not fill the live context"
            );
            assert!(
                estimated > reported,
                "the accepted answer must still be estimated"
            );
            let billed = actor.chat_state_handle.get_last_turn_usage().await;
            let accepted = actor.chat_state_handle.get_last_attempt_usage().await;
            let meta = crate::agent::mvp_agent::build_prompt_response_meta(
                crate::agent::mvp_agent::PromptResponseMetaArgs {
                    session_id: "retry-bill",
                    prompt_id: "retry-bill",
                    total_tokens: estimated,
                    model_id: "test",
                    last_turn_usage: billed.as_ref(),
                    last_attempt_usage: accepted.as_ref(),
                    prompt_usage: None,
                    cancellation_category: None,
                    cancellation_context: None,
                    cancel_trigger: None,
                    structured_output: None,
                    tool_overrides: None,
                    project_trusted: None,
                    left_out: Default::default(),
                },
            );
            assert_eq!(meta["billedTotalTokens"], 90_000);
            assert!(meta.get("inputTokens").is_none());
        })
    });
}

#[test]
fn size_repair_keeps_the_picture_for_the_next_turn() {
    on_session_stack(|| {
        run_paused(|| async {
            let server = MockInferenceServer::start().await.unwrap();
            server.enqueue_response(
                STEP_PATH,
                ScriptedResponse::json(
                    400,
                    serde_json::json!({"error": {
                        "message": "Request too large",
                        "code": "payload_too_large"
                    }}),
                ),
            );
            server.set_response("answer");
            let (actor, _) = actor_under_test(
                &server,
                SessionKind::Main,
                fuigo_sampler::RetryPolicy {
                    max_retries: 2,
                    ..Default::default()
                },
                false,
            )
            .await;
            let mut query = fuigo_sampling_types::ConversationItem::user("Review this picture");
            query.add_image(STEP_IMAGE);
            actor.chat_state_handle.replace_conversation(vec![query]);

            for prompt in ["first", "next"] {
                let result = actor
                    .process_conversation_turn_with_recovery(
                        prompt,
                        None,
                        None,
                        None,
                        &mut length_salvage::LengthSalvage::new(None),
                    )
                    .await;
                assert!(matches!(result, Ok(TurnOutcome::Completed { .. })));
                actor.chat_state_handle.push_user_message(
                    fuigo_sampling_types::ConversationItem::user("Keep reviewing"),
                );
            }
            let bodies = server.request_bodies();
            let [first, smaller, next] = bodies.as_slice() else {
                panic!("expected an initial request, a reduced request, and the next turn");
            };
            assert!(first.to_string().contains(STEP_IMAGE));
            assert!(!smaller.to_string().contains(STEP_IMAGE));
            assert!(next.to_string().contains(STEP_IMAGE));
        })
    });
}

#[test]
fn step_limit_counts_compaction_and_reserves_the_answer() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    on_session_stack(|| {
        let _home = fuigo_test_support::FuigoHome::new();
        run_paused(|| async {
            use fuigo_test_support::sse::responses_api_script_exact;
            for (limit, last_error) in [("4", None), ("4", Some(502)), ("3", Some(413))] {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(STEP_PATH, ScriptedResponse::text(502, "first fault"));
                server.enqueue_response(STEP_PATH, ScriptedResponse::text(413, "too large"));
                let summary = format!("<summary>{}</summary>", "Review progress. ".repeat(60));
                server.enqueue_response(
                    STEP_PATH,
                    ScriptedResponse::sse(responses_api_script_exact(&summary, "test")),
                );
                if last_error == Some(502) {
                    server.enqueue_response(
                        STEP_PATH,
                        ScriptedResponse::json(
                            502,
                            serde_json::json!({"error": {"message": "last fault"}}),
                        ),
                    );
                }
                server.set_response("review complete");
                let result = limited_turn(&server, limit, false).await;
                if let Some(status) = last_error {
                    let err = result.err().expect("the last failure must stand");
                    assert_eq!(
                        crate::sampling::error::http_status_from_error(&err),
                        Some(status)
                    );
                    if status == 502 {
                        let detail = crate::sampling::error::acp_error_text(&err);
                        assert!(detail.contains("last fault"), "{detail}");
                    }
                } else {
                    assert!(matches!(result, Ok(TurnOutcome::Completed { .. })));
                }
                let bodies = server.request_bodies();
                if limit == "3" {
                    assert_eq!(bodies.len(), 2, "one slot left cannot fund a summary");
                } else {
                    assert_eq!(bodies.len(), 4);
                    assert!(bodies[2].to_string().contains("summary"));
                    assert!(bodies[3].to_string().contains("Review progress."));
                }
            }
            // The summary retry and the smaller-input fallback must both leave the last send.
            for status in [502, 413] {
                let server = MockInferenceServer::start().await.unwrap();
                server.enqueue_response(STEP_PATH, ScriptedResponse::text(413, "too large"));
                server.enqueue_response(STEP_PATH, ScriptedResponse::text(status, "failed"));
                let err = limited_turn(&server, "3", false)
                    .await
                    .err()
                    .expect("failed summary");
                assert_eq!(server.request_count_for(STEP_PATH), 2);
                let upstream = crate::sampling::error::upstream_from_acp(&err);
                assert_eq!(upstream.http_status, Some(status));
            }
        })
    });
}

#[test]
fn step_limit_covers_all_tries_of_a_typed_compact() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    on_session_stack(|| {
        let _home = fuigo_test_support::FuigoHome::new();
        run_paused(|| async {
            for (limit, expected) in [("1", 1), ("2", 2)] {
                let server = MockInferenceServer::start().await.unwrap();
                for _ in 0..6 {
                    server.enqueue_response(STEP_PATH, ScriptedResponse::text(502, "fault"));
                }
                limited(&server, limit, false, async |actor| {
                    actor.run_compact(None).await
                })
                .await
                .expect_err("every summary request failed");
                assert_eq!(server.request_count_for(STEP_PATH), expected);
            }
        })
    });
}

#[test]
fn step_limit_allows_the_reduced_photo_request_only_inside_the_limit() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    on_session_stack(|| {
        let _home = fuigo_test_support::FuigoHome::new();
        run_paused(|| async {
            for (limit, expected) in [("1", 1), ("2", 2), ("3", 3)] {
                let server = MockInferenceServer::start().await.unwrap();
                if limit != "1" {
                    server.enqueue_response(STEP_PATH, ScriptedResponse::text(502, "fault"));
                }
                server.enqueue_response(STEP_PATH, ScriptedResponse::text(413, "too large"));
                server.set_response("answer without pictures");
                let result = limited_turn(&server, limit, true).await;
                let bodies = server.request_bodies();
                assert_eq!(bodies.len(), expected);
                for (i, body) in bodies.iter().enumerate() {
                    assert_eq!(body.to_string().contains(STEP_IMAGE), i < 2);
                }
                if limit == "3" {
                    assert!(matches!(result, Ok(TurnOutcome::Completed { .. })));
                } else {
                    let err = result
                        .err()
                        .expect("the image retry cannot exceed the limit");
                    assert_eq!(
                        crate::sampling::error::http_status_from_error(&err),
                        Some(413)
                    );
                }
            }
        })
    });
}

#[test]
fn step_limit_restarts_after_a_tool_result() {
    if fuigo_test_support::env::rerun_in_own_process() {
        return;
    }
    on_session_stack(|| {
        let _home = fuigo_test_support::FuigoHome::new();
        run_paused(|| async {
            let server = MockInferenceServer::start().await.unwrap();
            let call = fuigo_test_support::sse::responses_api_reasoning_then_tool_call_events(
                "record progress",
                "call_progress",
                "todo_write",
                super::disk_full_tests::TODO_ARGS,
                "test",
            );
            server.enqueue_response(STEP_PATH, ScriptedResponse::sse(call));
            server.enqueue_response(STEP_PATH, ScriptedResponse::text(502, "second step failed"));
            let err = limited_turn(&server, "1", false)
                .await
                .err()
                .expect("second step failed");
            assert_eq!(
                crate::sampling::error::http_status_from_error(&err),
                Some(502)
            );
            let bodies = server.request_bodies();
            assert_eq!(bodies.len(), 2);
            assert!(bodies[1]["input"].as_array().unwrap().iter().any(|item| {
                item["type"] == "function_call_output" && item["call_id"] == "call_progress"
            }));
        })
    });
}
