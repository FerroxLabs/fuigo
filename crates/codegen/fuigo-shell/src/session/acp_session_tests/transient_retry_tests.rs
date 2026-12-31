//! Pins `handle_sampling_failure`'s transient arm: eligible kinds retry while budget remains.
//! Exhaustion and the kill switch fall through, and kinds with their own recovery path stay untouched.

use super::support::*;
use super::*;
use std::sync::Arc;
use tokio::sync::mpsc;

fn error_of_kind(
    kind: fuigo_sampler::SamplingErrorKind,
    status_code: Option<u16>,
) -> fuigo_sampler::SamplingErrorInfo {
    fuigo_sampler::SamplingErrorInfo {
        kind,
        message: "test sampling failure".to_string(),
        status_code,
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

async fn make_actor() -> (Arc<SessionActor>, mpsc::UnboundedReceiver<PersistenceMsg>) {
    let (gateway_tx, _) = mpsc::unbounded_channel();
    let (persistence_tx, persistence_rx) = mpsc::unbounded_channel();
    let actor = create_test_actor(50_000, 100_000, 85, gateway_tx, persistence_tx).await;
    (Arc::new(actor), persistence_rx)
}

/// The eligibility classifier is a closed set: transient infrastructure kinds retry, everything with its own recovery or UX stays terminal.
#[test]
fn transient_retry_eligibility_truth_table() {
    use fuigo_sampler::SamplingErrorKind as K;

    assert!(transient_retry_eligible(&error_of_kind(
        K::IdleTimeout,
        None
    )));
    assert!(transient_retry_eligible(&error_of_kind(K::Http, None)));
    for status in [500, 502, 503, 504, 520, 530] {
        assert!(
            transient_retry_eligible(&error_of_kind(K::Api, Some(status))),
            "5xx Api ({status}) must be eligible"
        );
    }

    // Matches `is_retryable_api_status`: origin-TLS 52x, client errors (including 408 and 429), and status-less Api all fail closed
    for status in [
        Some(525),
        Some(526),
        Some(400),
        Some(404),
        Some(408),
        Some(422),
        Some(429),
        None,
    ] {
        assert!(
            !transient_retry_eligible(&error_of_kind(K::Api, status)),
            "Api ({status:?}) must stay terminal"
        );
    }

    for kind in [
        K::Auth,
        K::Serialization,
        K::RateLimited,
        K::EmptyResponse,
        K::MaxTokensTruncation,
        K::DoomLoopDetected,
    ] {
        assert!(
            !transient_retry_eligible(&error_of_kind(kind, None)),
            "{kind:?} must not enter the transient retry arm"
        );
    }
}

/// Vetoes mirror `is_retry_vetoed`: `x-should-retry: false` and context-window overflow, whatever status wrapped them.
#[test]
fn retry_vetoes_mirror_sampler_classifier() {
    use fuigo_sampler::SamplingErrorKind as K;

    for kind in [K::IdleTimeout, K::Http] {
        let mut error = error_of_kind(kind, None);
        error.should_retry = Some(false);
        assert!(
            !transient_retry_eligible(&error),
            "{kind:?} with should_retry=false must stay terminal"
        );
    }
    let mut vetoed = error_of_kind(K::Api, Some(503));
    vetoed.should_retry = Some(false);
    assert!(!transient_retry_eligible(&vetoed));

    let mut overflow = error_of_kind(K::Api, Some(500));
    overflow.message =
        "This model's maximum context length is 262144 tokens, please reduce".to_string();
    assert!(
        !transient_retry_eligible(&overflow),
        "5xx-wrapped context overflow must stay terminal"
    );
    for code in ["context_length_exceeded", "model_unavailable"] {
        let mut error = error_of_kind(K::Api, Some(503));
        error.error_code = Some(fuigo_sampling_types::ApiErrorCode::parse(code));
        assert!(!transient_retry_eligible(&error), "{code}");
    }
}

/// A Flux 503 with a few-attempt code already spent its attempts in the sampler; the turn does not resubmit it.
/// The same 503 with the name only in the old error field, or away from Flux, keeps the transient arm.
#[test]
fn bounded_flux_refusals_are_not_resubmitted() {
    use fuigo_sampler::SamplingErrorKind as K;
    let with = |flux_routed: bool, field: &str, code: &str| {
        let mut error = error_of_kind(K::Api, Some(503));
        let body =
            serde_json::json!({"error": {"message": "Flux could not do that.", field: code}});
        error.upstream_details = fuigo_sampling_types::error::UpstreamError {
            flux_routed,
            ..Default::default()
        }
        .with_body(503, body.to_string().as_bytes());
        error
    };
    for code in [
        "billing_system_degraded",
        "cloud_home_gate_unavailable",
        "cloud_home_state_lost",
        "cloud_home_billing_gate_off",
        "cloud_home_gate_disabled",
    ] {
        assert!(
            !transient_retry_eligible(&with(true, "code", code)),
            "{code}"
        );
        assert!(
            transient_retry_eligible(&with(true, "error", code)),
            "{code} in the old field"
        );
        assert!(
            transient_retry_eligible(&with(false, "code", code)),
            "{code} off Flux"
        );
    }
    assert!(transient_retry_eligible(&with(true, "code", "503")));
    assert!(transient_retry_eligible(&with(true, "code", "media_busy")));
}

/// The backoff ladder is indexed by attempts already used and clamps at the last rung.
#[test]
fn backoff_ladder_clamps_at_last_rung() {
    use std::time::Duration;
    assert_eq!(transient_backoff_delay(0), Duration::from_secs(2));
    assert_eq!(transient_backoff_delay(1), Duration::from_secs(10));
    assert_eq!(transient_backoff_delay(2), Duration::from_secs(30));
    assert_eq!(transient_backoff_delay(9), Duration::from_secs(30));
    // These literals pin the bounds so raising one forces a deliberate test edit
    assert_eq!(MAX_TRANSIENT_TURN_RETRIES, 3);
    assert_eq!(MAX_TRANSIENT_RETRIES_PER_PROMPT, 10);
    assert_eq!(MAX_TRANSIENT_RETRY_WINDOW, Duration::from_secs(600));
}

/// The first idle-timeout failure of a step backs off and resubmits rather than killing the turn.
#[tokio::test(flavor = "current_thread")]
async fn idle_timeout_first_failure_requests_resubmit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::IdleTimeout, None),
                    0,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            match result {
                Ok(SamplerFailureRecovery::RetryTransient { kind, .. }) => {
                    assert_eq!(kind, fuigo_sampler::SamplingErrorKind::IdleTimeout);
                }
                Ok(_) => panic!("expected RetryTransient, got another recovery"),
                Err(e) => panic!("first idle timeout must not be terminal: {e:?}"),
            }
        })
        .await;
}

/// A 503 that exhausted the sampler's internal retries gets the same turn-level resubmit.
#[tokio::test(flavor = "current_thread")]
async fn server_error_first_failure_requests_resubmit() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::Api, Some(503)),
                    0,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            match result {
                Ok(SamplerFailureRecovery::RetryTransient { status_code, .. }) => {
                    assert_eq!(status_code, Some(503));
                }
                Ok(_) => panic!("expected RetryTransient, got another recovery"),
                Err(e) => panic!("first 503 must not be terminal: {e:?}"),
            }
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn exhausted_budget_falls_through_to_terminal() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::IdleTimeout, None),
                    0,
                    transient_state(MAX_TRANSIENT_TURN_RETRIES, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                result.is_err(),
                "an idle timeout past the retry budget must surface as terminal"
            );
        })
        .await;
}

/// The kill switch disables the arm even with full budget.
#[tokio::test(flavor = "current_thread")]
async fn kill_switch_disables_the_arm() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::IdleTimeout, None),
                    0,
                    transient_state(0, false),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                result.is_err(),
                "with the kill switch off, an eligible failure must stay terminal"
            );
        })
        .await;
}

/// Budgeted workflow children never enter the arm: the guards that account token usage run before it and fail closed to a terminal error.
#[tokio::test(flavor = "current_thread")]
async fn budgeted_workflow_child_stays_terminal() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (gateway_tx, _) = mpsc::unbounded_channel();
            let (persistence_tx, _rx) = mpsc::unbounded_channel();
            let mut actor =
                create_test_actor(50_000, 100_000, 85, gateway_tx, persistence_tx).await;
            actor.tool_context.task_output_token_budget = Some(
                crate::tools::tool_context::TaskOutputTokenBudget::limited(1_000),
            );
            let actor = Arc::new(actor);
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::Api, Some(503)),
                    0,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                result.is_err(),
                "an eligible 503 in a budgeted child must stay terminal"
            );
        })
        .await;
}

/// Empty responses stay terminal regardless of budget, the invariant the replay-buffer tests also pin for reasoning-only doom loops.
#[tokio::test(flavor = "current_thread")]
async fn empty_response_stays_terminal_with_full_budget() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::EmptyResponse, None),
                    0,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                result.is_err(),
                "empty response must stay terminal, not enter the transient retry arm"
            );
        })
        .await;
}

/// A status-less terminal failure reaches the client as an object with `message` and `error_kind`.
/// Before 1.0.18 every such kind (empty_response, idle_timeout, http, cancelled, ...) went out as a bare string that JSON clients drop.
#[tokio::test(flavor = "current_thread")]
async fn status_less_terminal_failures_reach_the_client_as_typed_objects() {
    use fuigo_sampler::SamplingErrorKind as K;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            for kind in [
                K::EmptyResponse,
                K::IdleTimeout,
                K::Http,
                K::Api,
                K::Serialization,
                K::DoomLoopDetected,
                K::Cancelled,
                K::RateLimited,
            ] {
                let result = actor
                    .handle_sampling_failure(
                        error_of_kind(kind, None),
                        0,
                        // Transient retries disabled so the eligible kinds take the terminal arm too
                        transient_state(0, false),
                        false,
                        crate::session::acp_session::TurnParkState::Fresh,
                    )
                    .await;
                let Err(err) = result else {
                    panic!("{kind:?} must be terminal here");
                };
                let wire = serde_json::to_value(&err).expect("serialize acp error");
                let data = &wire["data"];
                assert!(
                    data.is_object(),
                    "{kind:?}: error.data must be an object, got {wire}"
                );
                assert_eq!(data["error_kind"], kind.as_str(), "{kind:?}: {wire}");
                assert_eq!(data["message"], "test sampling failure", "{kind:?}: {wire}");
                assert!(data.get("http_status").is_none(), "{kind:?}: {wire}");
            }
        })
        .await;
}

/// The cumulative per-prompt cap holds even with a fresh per-step budget: long agentic prompts must not multiply retries by round count.
#[tokio::test(flavor = "current_thread")]
async fn prompt_total_cap_vetoes_even_with_fresh_step_budget() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let state = TransientRetryState {
                prompt_attempts: MAX_TRANSIENT_RETRIES_PER_PROMPT,
                ..transient_state(0, true)
            };
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::Api, Some(503)),
                    0,
                    state,
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                result.is_err(),
                "a spent prompt budget must stay terminal even with step budget left"
            );
        })
        .await;
}

/// A recovery episode older than the wall-clock window is terminal.
/// Idle stalls burn a detector cycle per attempt, so count alone cannot bound time.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn episode_window_vetoes_after_wall_clock_budget() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            // Paused clock: advance past the window instead of back-dating a live monotonic clock (which underflows on a freshly booted host)
            let episode_start = Some(tokio::time::Instant::now());
            tokio::time::advance(MAX_TRANSIENT_RETRY_WINDOW + std::time::Duration::from_secs(1))
                .await;
            let state = TransientRetryState {
                episode_start,
                ..transient_state(0, true)
            };
            let result = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::IdleTimeout, None),
                    0,
                    state,
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                result.is_err(),
                "an episode past the wall-clock window must stay terminal"
            );
        })
        .await;
}

/// Deterministic image rejections are excluded however the proxy wrapped them: the sampler's own classifier already stripped images and gave up.
#[tokio::test(flavor = "current_thread")]
async fn invalid_image_code_is_never_transient_retried() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let mut error = error_of_kind(fuigo_sampler::SamplingErrorKind::Api, Some(500));
            error.error_code = Some(fuigo_sampling_types::ApiErrorCode::InvalidImage);
            let result = actor
                .handle_sampling_failure(
                    error,
                    0,
                    transient_state(0, true),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                result.is_err(),
                "an invalid_image 500 must stay terminal, not be resent three more times"
            );
        })
        .await;
}

/// One send budget covers the sampler's own resends and the turn loop's resubmits: a call that already made as many sends
/// as `FUIGO_MAX_RETRIES` allows stays terminal even with step and prompt budget left; below the cap it resubmits and
/// reports the sends so far.
#[tokio::test(flavor = "current_thread")]
async fn sends_already_made_count_against_the_one_send_budget() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (actor, _rx) = make_actor().await;
            let capped = |sends_used| TransientRetryState {
                sends_used,
                send_cap: 3,
                ..transient_state(0, true)
            };
            let spent = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::Api, Some(503)),
                    3,
                    capped(3),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                spent.is_err(),
                "three sends under a cap of three leave no resubmit"
            );
            let spent_by_sampler = actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::Api, Some(503)),
                    3,
                    capped(0),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await;
            assert!(
                spent_by_sampler.is_err(),
                "the sampler spent all three sends"
            );
            match actor
                .handle_sampling_failure(
                    error_of_kind(fuigo_sampler::SamplingErrorKind::Api, Some(503)),
                    2,
                    capped(2),
                    false,
                    crate::session::acp_session::TurnParkState::Fresh,
                )
                .await
            {
                Ok(SamplerFailureRecovery::RetryTransient { sends, .. }) => assert_eq!(sends, 2),
                _ => panic!("two sends under a cap of three still resubmit"),
            }
        })
        .await;
}

/// A provider that sent nothing for the whole resend window is resubmitted once; one that showed output as before.
#[tokio::test(flavor = "current_thread")]
async fn silence_past_the_resend_window_is_not_resubmitted() {
    use fuigo_sampler::SamplingErrorKind as K;
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for (kind, earlier, output, resubmits) in [
                (K::IdleTimeout, 0, false, true),
                (K::Http, 0, false, true),
                (K::IdleTimeout, 1, false, false),
                (K::Http, 1, false, false),
                (K::IdleTimeout, 1, true, true),
                (K::Http, 1, true, true),
            ] {
                let (actor, _rx) = make_actor().await;
                if output {
                    actor.unaccepted_output.note_emitted();
                }
                let transient = TransientRetryState {
                    first_send_at: Some(
                        tokio::time::Instant::now() - fuigo_sampler::retry::RESEND_WINDOW,
                    ),
                    ..transient_state(earlier, true)
                };
                let result = actor
                    .handle_sampling_failure(
                        error_of_kind(kind, None),
                        1,
                        transient,
                        false,
                        crate::session::acp_session::TurnParkState::Fresh,
                    )
                    .await;
                assert_eq!(
                    matches!(result, Ok(SamplerFailureRecovery::RetryTransient { .. })),
                    resubmits,
                    "{kind:?}, earlier resubmits: {earlier}, output shown: {output}"
                );
            }
        })
        .await;
}
