//! Coverage of 429 handling in the turn loop against a mock server, plus the harness that bursts more subagent turns than the concurrency cap.

use super::support::*;
use super::*;
use fuigo_test_support::{MockInferenceServer, MockModelEntry, ScriptedResponse};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy)]
pub(super) enum SessionKind {
    Main,
    Subagent,
}

pub(super) fn rate_limited_reply(retry_after_secs: u64) -> ScriptedResponse {
    let mut reply = ScriptedResponse::text(429, "concurrent sampling cap exceeded");
    reply
        .headers
        .push(("retry-after".to_string(), retry_after_secs.to_string()));
    reply
}

pub(super) type CapturedRetries =
    Arc<std::sync::Mutex<Vec<crate::extensions::notification::RetryState>>>;

pub(super) fn drain_gateway(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>,
) -> CapturedRetries {
    use crate::extensions::notification::{SessionNotification, SessionUpdate};
    let captured: CapturedRetries = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = captured.clone();
    tokio::task::spawn_local(async move {
        while let Some(msg) = rx.recv().await {
            match msg {
                fuigo_acp_lib::AcpClientMessage::SessionNotification(args) => {
                    let _ = args.response_tx.send(Ok(()));
                }
                fuigo_acp_lib::AcpClientMessage::ExtNotification(args)
                    if args.request.method.as_ref() == "fuigo/session_notification" =>
                {
                    if let Ok(SessionNotification {
                        update: SessionUpdate::RetryState(rs),
                        ..
                    }) = serde_json::from_str::<SessionNotification>(args.request.params.get())
                    {
                        sink.lock().unwrap().push(rs);
                    }
                }
                _ => {}
            }
        }
    });
    captured
}

/// Serves the persistence messages a turn depends on: flush acks, and the durable
/// execution-state mutations an [`crate::session::execution_state::Execution`] makes
/// (admission, settlement, terminal receipt), against a temporary state directory.
/// Tests that never open an execution see no mutations, so the directory stays unused.
pub(super) fn drain_persistence(mut rx: tokio::sync::mpsc::UnboundedReceiver<PersistenceMsg>) {
    tokio::task::spawn_local(async move {
        let dir = tempfile::tempdir().expect("execution-state fixture directory");
        while let Some(msg) = rx.recv().await {
            match msg {
                PersistenceMsg::FlushAndAck { respond_to } => {
                    let _ = respond_to.send(Ok(()));
                }
                PersistenceMsg::ExecutionState {
                    mutation,
                    respond_to,
                } => {
                    let _ = respond_to
                        .send(crate::session::execution_state::apply(dir.path(), mutation).await);
                }
                PersistenceMsg::CommitCompactionAndAck { respond_to, .. } => {
                    let _ = respond_to.send(Ok(()));
                }
                _ => {}
            }
        }
    });
}

pub(super) fn sampler_surfaces_429() -> fuigo_sampler::RetryPolicy {
    fuigo_sampler::RetryPolicy {
        max_retries: 5,
        rate_limit_retry_threshold: fuigo_sampler::RATE_LIMIT_RETRY_DISABLED,
        ..Default::default()
    }
}

fn sampler_retries_429() -> fuigo_sampler::RetryPolicy {
    fuigo_sampler::RetryPolicy {
        max_retries: 5,
        rate_limit_retry_threshold: fuigo_sampler::RATE_LIMIT_RETRY_THRESHOLD,
        ..Default::default()
    }
}

pub(super) async fn actor_under_test(
    server: &MockInferenceServer,
    session: SessionKind,
    retry_policy: fuigo_sampler::RetryPolicy,
    transient_retry_enabled: bool,
) -> (Arc<SessionActor>, CapturedRetries) {
    actor_under_test_with_gateway(
        server,
        session,
        retry_policy,
        transient_retry_enabled,
        drain_gateway,
    )
    .await
}

/// [`actor_under_test`] with a caller-supplied consumer for the client gateway, for tests that assert on more than `RetryState`.
/// The session event queue is not drained, so buffered updates (the model's answer chunks) never reach the gateway.
pub(super) async fn actor_under_test_with_gateway<T>(
    server: &MockInferenceServer,
    session: SessionKind,
    retry_policy: fuigo_sampler::RetryPolicy,
    transient_retry_enabled: bool,
    drain: impl FnOnce(tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>) -> T,
) -> (Arc<SessionActor>, T) {
    let (actor, captured, _event_rx) = build_actor_under_test(
        server,
        session,
        retry_policy,
        transient_retry_enabled,
        drain,
        None,
    )
    .await;
    (actor, captured)
}

/// [`actor_under_test_with_gateway`] under a session id of the caller's choosing.
///
/// Every other test actor answers to `test-actor`, and the live-execution registry has one
/// slot per session id: a test that registers an `Execution` under the shared id is visible
/// to every test that resolves a side call through `Execution::current`. Its own id removes
/// the collision instead of serialising against part of it.
pub(super) async fn actor_under_test_for_session<T>(
    server: &MockInferenceServer,
    session: SessionKind,
    retry_policy: fuigo_sampler::RetryPolicy,
    transient_retry_enabled: bool,
    drain: impl FnOnce(tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>) -> T,
    session_id: &str,
) -> (Arc<SessionActor>, T) {
    let (actor, captured, _event_rx) = build_actor_under_test(
        server,
        session,
        retry_policy,
        transient_retry_enabled,
        drain,
        Some(session_id),
    )
    .await;
    (actor, captured)
}

/// [`actor_under_test_with_gateway`] whose session event queue is drained through [`SessionActor::handle_session_event`], as `run_session` does.
/// Answer chunks and every other queued update reach the gateway in the order the client would see them.
pub(super) async fn actor_under_test_with_event_pump<T>(
    server: &MockInferenceServer,
    session: SessionKind,
    retry_policy: fuigo_sampler::RetryPolicy,
    transient_retry_enabled: bool,
    drain: impl FnOnce(tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>) -> T,
) -> (Arc<SessionActor>, T) {
    let (actor, captured, mut event_rx) = build_actor_under_test(
        server,
        session,
        retry_policy,
        transient_retry_enabled,
        drain,
        None,
    )
    .await;
    let pump = actor.clone();
    tokio::task::spawn_local(async move {
        let mut replay_buffer =
            crate::agent::update_chunk_merge::ReplayBuffer::new(pump.buffering_settings.clone());
        while let Some(event) = event_rx.recv().await {
            pump.handle_session_event(event, &mut replay_buffer).await;
            if event_rx.is_empty() {
                // The loop's periodic flush, so nothing stays held once the queue is idle
                pump.handle_session_event(
                    SessionEvent::FlushReplay { respond_to: None },
                    &mut replay_buffer,
                )
                .await;
            }
        }
    });
    (actor, captured)
}

async fn build_actor_under_test<T>(
    server: &MockInferenceServer,
    session: SessionKind,
    retry_policy: fuigo_sampler::RetryPolicy,
    transient_retry_enabled: bool,
    drain: impl FnOnce(tokio::sync::mpsc::UnboundedReceiver<fuigo_acp_lib::AcpClientMessage>) -> T,
    session_id: Option<&str>,
) -> (
    Arc<SessionActor>,
    T,
    tokio::sync::mpsc::UnboundedReceiver<SessionEvent>,
) {
    let sampler_max_retries = retry_policy.max_retries;
    let sampling_cfg = fuigo_sampler::SamplerConfig {
        base_url: server.url(),
        model: "test".to_string(),
        api_backend: fuigo_sampler::ApiBackend::Responses,
        context_window: 256_000,
        max_retries: Some(sampler_max_retries),
        idle_timeout_secs: Some(30),
        ..Default::default()
    };
    let (sampler_event_tx, sampler_event_rx) =
        tokio::sync::mpsc::unbounded_channel::<fuigo_sampler::SamplingEvent>();
    let sampler_handle =
        fuigo_sampler::SamplerActor::spawn(sampling_cfg, retry_policy, sampler_event_tx);

    let (gateway_tx, gateway_rx) = tokio::sync::mpsc::unbounded_channel();
    let captured = drain(gateway_rx);
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel();
    drain_persistence(persistence_rx);

    let (mut actor, event_rx) =
        create_test_actor_ex(0, 256_000, 85, gateway_tx, persistence_tx).await;
    actor.sampler_handle = sampler_handle;
    if let Some(session_id) = session_id {
        actor.session_info.id = agent_client_protocol::SessionId::new(session_id);
    }
    actor.startup_hints.is_subagent = matches!(session, SessionKind::Subagent);
    actor.transient_retry_enabled = transient_retry_enabled;
    // The per-turn config push carries the shell's max_retries; mirror the policy.
    actor.max_retries = sampler_max_retries;

    let mut cfg = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("test actor has sampling config");
    cfg.base_url = server.url();
    cfg.api_backend = fuigo_sampling_types::ApiBackend::Responses;
    cfg.model = "test".to_string();
    actor.chat_state_handle.update_sampling_config(cfg);

    let actor = Arc::new(actor);
    {
        // Sampler-event drainer, matching the production run loop.
        let drainer = actor.clone();
        let mut sampler_event_rx = sampler_event_rx;
        tokio::task::spawn_local(async move {
            while let Some(event) = sampler_event_rx.recv().await {
                drainer.handle_sampling_event(event).await;
            }
        });
    }
    (actor, captured, event_rx)
}

pub(super) async fn conversation_request(actor: &Arc<SessionActor>) -> ConversationRequest {
    actor
        .chat_state_handle
        .build_request(
            Vec::new(),
            None,
            false,
            None,
            actor.session_id_string(),
            "req-rate-limit-test".to_string(),
        )
        .await
        .expect("chat state actor should be alive")
}

pub(super) async fn pump_local_tasks() {
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
}

/// F023: a per-model `rate_limit_retry_threshold` survives session request reconstruction and hands 429s to the sampler,
/// so the separate subagent wait loop is switched off (one 429 layer per role, never stacked).
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn explicit_sampler_threshold_disables_subagent_wait_budget() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Subagent, sampler_surfaces_429(), true)
                    .await;
            let mut config = actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .expect("test actor has sampling config");
            config.max_retries = Some(3);
            config.rate_limit_retry_threshold = Some(4);
            actor.chat_state_handle.update_sampling_config(config);

            let reconstructed = actor
                .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
                .await;
            assert_eq!(
                reconstructed.max_retries,
                Some(3),
                "session request reconstruction must preserve the model retry budget"
            );
            assert_eq!(
                reconstructed.rate_limit_retry_threshold,
                Some(4),
                "session request reconstruction must preserve the model threshold"
            );
            let config = actor
                .chat_state_handle
                .get_sampling_config()
                .await
                .expect("test actor has sampling config");
            let budget = actor.rate_limit_wait_budget(config.rate_limit_retry_threshold);

            assert!(
                !budget.can_wait(),
                "an explicit sampler threshold must disable the separate subagent 429 wait loop"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn subagent_429_wait_is_owned_and_capped_by_the_pacer() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response("/v1/responses", rate_limited_reply(90));

            let (actor, _retries) =
                actor_under_test(&server, SessionKind::Subagent, sampler_surfaces_429(), true)
                    .await;
            let request = conversation_request(&actor).await;
            let requests_before = server.request_count();
            let mut budget = actor.rate_limit_wait_budget(None);

            let started = tokio::time::Instant::now();
            let outcome = tokio::time::timeout(
                Duration::from_secs(300),
                actor.run_turn_via_sampler(
                    request,
                    &mut budget,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                ),
            )
            .await
            .expect("turn must finish within timeout");
            let waited = started.elapsed();

            match outcome {
                Ok(SamplerTurnOutcome::Response(..)) => {}
                Ok(_) => panic!("expected a Response outcome after the second submission"),
                Err(err) => panic!("subagent turn must survive the 429: {err:?}"),
            }
            assert_eq!(
                server.request_count(),
                requests_before + 2,
                "the surfaced 429 plus the pacer's one resubmit"
            );
            assert_eq!(
                budget.attempts_used(),
                1,
                "the pacer must see and pace the 429 itself; the sampler did not absorb it"
            );
            assert!(
                waited >= Duration::from_secs(20) && waited <= Duration::from_secs(40),
                "one pacer wait capped near 30s, not the raw 90s hint or a stacked wait: {waited:?}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn paced_wait_notifies_the_client_with_a_retrying_state() {
    use crate::extensions::notification::RetryState;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            server.enqueue_response("/v1/responses", rate_limited_reply(1));

            let (actor, retries) =
                actor_under_test(&server, SessionKind::Subagent, sampler_surfaces_429(), true)
                    .await;
            let request = conversation_request(&actor).await;
            let mut budget = actor.rate_limit_wait_budget(None);

            let outcome = tokio::time::timeout(
                Duration::from_secs(30),
                actor.run_turn_via_sampler(
                    request,
                    &mut budget,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                ),
            )
            .await
            .expect("turn must finish within timeout");
            assert!(matches!(outcome, Ok(SamplerTurnOutcome::Response(..))));

            pump_local_tasks().await;

            let retrying: Vec<_> = retries
                .lock()
                .unwrap()
                .iter()
                .filter_map(|rs| match rs {
                    RetryState::Retrying {
                        attempt,
                        max_retries,
                        reason,
                        ..
                    } => Some((*attempt, *max_retries, reason.clone())),
                    _ => None,
                })
                .collect();

            assert_eq!(retrying.len(), 1, "one paced wait must notify exactly once");
            let (attempt, max_retries, reason) = &retrying[0];
            assert_eq!(*attempt, 1);
            assert_eq!(*max_retries, 8, "default subagent attempt budget");
            assert!(
                reason.contains("waiting"),
                "reason should be legible: {reason}"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn exhausted_subagent_budget_notifies_exhausted_with_the_attempts_taken() {
    use crate::extensions::notification::RetryState;
    use crate::session::acp_session::RateLimitWaitConfig;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                .await
                .expect("mock inference server");
            for _ in 0..=RateLimitWaitConfig::DEFAULT_MAX_ATTEMPTS {
                server.enqueue_response("/v1/responses", rate_limited_reply(1));
            }

            let (actor, retries) =
                actor_under_test(&server, SessionKind::Subagent, sampler_surfaces_429(), true)
                    .await;
            let request = conversation_request(&actor).await;
            let mut budget = actor.rate_limit_wait_budget(None);

            let outcome = tokio::time::timeout(
                Duration::from_secs(60),
                actor.run_turn_via_sampler(
                    request,
                    &mut budget,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                ),
            )
            .await
            .expect("turn must finish within timeout");
            match outcome {
                Err(err) => assert_eq!(
                    i32::from(err.code),
                    crate::sampling::error::RATE_LIMITED_ERROR_CODE,
                    "an exhausted budget must surface the rate-limited terminal: {err:?}"
                ),
                Ok(_) => panic!("a budget spent on 429s must fail the turn"),
            }

            pump_local_tasks().await;

            let exhausted: Vec<_> = retries
                .lock()
                .unwrap()
                .iter()
                .filter_map(|rs| match rs {
                    RetryState::Exhausted {
                        attempts,
                        is_rate_limited,
                        ..
                    } => Some((*attempts, *is_rate_limited)),
                    _ => None,
                })
                .collect();

            assert_eq!(exhausted.len(), 1, "one terminal exhaustion notification");
            let (attempts, is_rate_limited) = exhausted[0];
            assert_eq!(
                attempts,
                RateLimitWaitConfig::DEFAULT_MAX_ATTEMPTS + 1,
                "the client must see the attempts made (the first plus each paced resend), not a first-try zero"
            );
            assert_eq!(attempts, server.request_count(), "every attempt reached the wire");
            assert!(is_rate_limited, "the terminal must be flagged rate-limited");
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn main_session_429_is_owned_by_the_sampler_never_the_pacer() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for (enqueued, expect_ok) in [(1usize, true), (2usize, false)] {
                let server =
                    MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
                        .await
                        .expect("mock inference server");
                for _ in 0..enqueued {
                    server.enqueue_response("/v1/responses", rate_limited_reply(1));
                }

                let (actor, _retries) =
                    actor_under_test(&server, SessionKind::Main, sampler_retries_429(), true).await;
                let request = conversation_request(&actor).await;
                let requests_before = server.request_count();
                let mut budget = actor.rate_limit_wait_budget(None);

                let outcome = tokio::time::timeout(
                    Duration::from_secs(30),
                    actor.run_turn_via_sampler(
                        request,
                        &mut budget,
                        transient_state(0, true),
                        false,
                        crate::session::acp_session::TurnParkState::Fresh,
                    ),
                )
                .await
                .expect("turn must finish within timeout");

                if expect_ok {
                    match outcome {
                        Ok(SamplerTurnOutcome::Response(..)) => {}
                        Ok(_) => panic!("expected a Response after the sampler's own retry"),
                        Err(err) => panic!("the sampler's own retry must recover: {err:?}"),
                    }
                } else {
                    match outcome {
                        Err(err) => assert_eq!(
                            i32::from(err.code),
                            crate::sampling::error::RATE_LIMITED_ERROR_CODE,
                            "terminal must carry the rate-limited code: {err:?}"
                        ),
                        Ok(_) => panic!("persistent 429 past the sampler budget must fail"),
                    }
                }
                assert_eq!(
                    server.request_count(),
                    requests_before + 2,
                    "the sampler's own attempt plus one retry (enqueued={enqueued})"
                );
                assert_eq!(
                    budget.attempts_used(),
                    0,
                    "a main session never paces the 429 (enqueued={enqueued})"
                );
            }
        })
        .await;
}

const BURST_SERVICE_TIME: Duration = Duration::from_millis(300);

struct BurstMetrics {
    completed: usize,
    failed: usize,
}

async fn run_burst(n: usize, cap: usize) -> BurstMetrics {
    let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")])
        .await
        .expect("mock inference server");
    server.set_inference_concurrency_cap(cap, BURST_SERVICE_TIME, 1);

    let mut turns = Vec::with_capacity(n);
    for _ in 0..n {
        let (actor, _retries) =
            actor_under_test(&server, SessionKind::Subagent, sampler_surfaces_429(), true).await;
        let request = conversation_request(&actor).await;
        turns.push((actor, request));
    }

    let handles: Vec<_> = turns
        .into_iter()
        .map(|(actor, request)| {
            tokio::task::spawn_local(async move {
                let mut budget = actor.rate_limit_wait_budget(None);
                tokio::time::timeout(
                    Duration::from_secs(60),
                    actor.run_turn_via_sampler(
                        request,
                        &mut budget,
                        transient_state(0, true),
                        false,
                        crate::session::acp_session::TurnParkState::Fresh,
                    ),
                )
                .await
                .expect("burst turn must finish within timeout")
            })
        })
        .collect();

    let mut completed = 0;
    let mut failed = 0;
    for handle in handles {
        match handle.await.expect("burst turn task must not panic") {
            Ok(SamplerTurnOutcome::Response(..)) => completed += 1,
            Ok(_) => panic!("unexpected recovery outcome in burst"),
            Err(err) => {
                assert_eq!(
                    i32::from(err.code),
                    crate::sampling::error::RATE_LIMITED_ERROR_CODE,
                    "burst failures must be rate-limited terminals: {err:?}"
                );
                failed += 1;
            }
        }
    }
    BurstMetrics { completed, failed }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn subagents_over_cap_all_complete_under_paced_time() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let metrics = run_burst(12, 4).await;
            assert_eq!(
                metrics.completed, 12,
                "every subagent turn must pace through the cap"
            );
            assert_eq!(
                metrics.failed, 0,
                "no turn may fail terminally under the cap"
            );
        })
        .await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn upstream_contract_real_turn_preserves_flux_and_litellm() {
    tokio::task::LocalSet::new().run_until(async {
        let inner = serde_json::json!({"error":{"type":"rate_limit_exceeded","state":"free_cap_reached","message":"monthly allowance exhausted"}});
        let wrapped = serde_json::json!({"error":{"message":format!("litellm.RateLimitError: {}{}", "prefix ".repeat(50), inner),"code":"429"}});
        let expected = serde_json::json!({"http_status":429,"type":"rate_limit_exceeded","state":"free_cap_reached","codes":["free_cap_reached","rate_limit_exceeded"],"retry_after_s":1});
        for (body, direct_codes) in [(inner, true), (wrapped, false)] {
            let mut expected = expected.clone();
            // A2.2 codes come from structured envelope slots; the legacy bounded
            // message walker additionally recovers state/type from wrapped text.
            if !direct_codes { expected.as_object_mut().unwrap().remove("codes"); }
            for (session, policy) in [
                    (SessionKind::Main, sampler_surfaces_429()),
                    (SessionKind::Subagent, sampler_surfaces_429()),
                    (SessionKind::Main, sampler_retries_429()),
                ] {
                let server = MockInferenceServer::start_with_models(vec![MockModelEntry::new("test")]).await.unwrap();
                for _ in 0..=crate::session::acp_session::RateLimitWaitConfig::DEFAULT_MAX_ATTEMPTS {
                    let mut reply = ScriptedResponse::text(429, body.to_string());
                    reply.headers.push(("retry-after".into(), "1".into()));
                    server.enqueue_response("/v1/responses", reply);
                }
                let (actor, retries) = actor_under_test_with_event_pump(&server, session, policy, true, drain_gateway).await;
                // Keep the explicit Flux route through every per-turn sampler rebuild.
                let mut routes = crate::agent::config::Config::default();
                routes.endpoints.fuigo_api_base_url = server.url();
                actor.models_manager.apply_config(routes);
                let request = conversation_request(&actor).await;
                let mut budget = actor.rate_limit_wait_budget(None);
                let result = actor.run_turn_via_sampler(request, &mut budget, transient_state(0, true), false, crate::session::acp_session::TurnParkState::Fresh).await;
                let err = match result { Err(err) => err, Ok(_) => panic!("429 must fail") };
                assert_eq!(i32::from(err.code), -32003);
                let data = err.data.unwrap();
                assert_eq!(data["upstream"], expected);
                assert!(data.get("http_status").is_none());
                pump_local_tasks().await;
                let notices = retries.lock().unwrap();
                assert!(!notices.is_empty());
                assert!(notices.iter().any(|n| matches!(n, crate::extensions::notification::RetryState::Failed { .. } | crate::extensions::notification::RetryState::Exhausted { .. })));
                assert!(!notices.iter().any(|n| matches!(n, crate::extensions::notification::RetryState::Retrying { .. })));
                for notice in notices.iter() {
                    assert_eq!(serde_json::to_value(notice).unwrap()["upstream"], expected);
                }
            }
        }
    }).await;
}
