use std::time::Duration;

use fuigo_sampler::{SamplingErrorInfo, SamplingErrorKind};
use pretty_assertions::assert_eq;

use fuigo_telemetry::events::RateLimitWaitOutcome;

use super::{
    BudgetLimit, RateLimitWaitBudget, RateLimitWaitConfig, RateLimitWaitDecision,
    RateLimitWaitSummary, WaitOutcome,
};

fn failure(kind: SamplingErrorKind, retry_after_secs: Option<u64>) -> SamplingErrorInfo {
    SamplingErrorInfo {
        kind,
        status_code: matches!(kind, SamplingErrorKind::RateLimited).then_some(429),
        message: "429 concurrent sampling cap exceeded".to_string(),
        is_retryable: false,
        retry_after_secs,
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

fn rate_limited(retry_after_secs: Option<u64>) -> SamplingErrorInfo {
    failure(SamplingErrorKind::RateLimited, retry_after_secs)
}

fn config(max_attempts: u32, max_total_wait: Duration) -> RateLimitWaitConfig {
    RateLimitWaitConfig {
        max_attempts,
        max_total_wait,
    }
}

async fn wait_out(decision: RateLimitWaitDecision) -> Duration {
    match decision {
        RateLimitWaitDecision::Wait { backoff, .. } => {
            tokio::time::advance(backoff).await;
            backoff
        }
        other => panic!("expected a wait, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn retry_after_hint_is_capped_and_jittered_like_any_other_wait() {
    let mut budget = RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default());

    let RateLimitWaitDecision::Wait { attempt, backoff } = budget.decide(&rate_limited(Some(120)))
    else {
        panic!("a subagent 429 within budget must wait");
    };

    assert_eq!(attempt, 1);
    let cap = fuigo_sampler::MAX_RETRY_BACKOFF;
    assert!(
        backoff >= cap.mul_f32(0.8) && backoff <= cap.mul_f32(1.2),
        "a 120s hint must be capped at {cap:?} and jittered, got {backoff:?}"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn cumulative_wait_not_wall_clock_bounds_the_budget() {
    let mut budget = RateLimitWaitBudget::for_subagent(config(8, Duration::from_secs(150)));
    let first = wait_out(budget.decide(&rate_limited(None))).await;
    budget.record_submission_accepted();
    tokio::time::advance(Duration::from_secs(10_000)).await;
    let RateLimitWaitDecision::Wait { attempt, backoff } = budget.decide(&rate_limited(None))
    else {
        panic!("a later 429 must still wait; the turn barely paused");
    };
    assert_eq!(attempt, 2);
    assert!(first + backoff <= Duration::from_secs(150));
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_wait_after_recovery_reopens_the_outcome() {
    let mut budget = RateLimitWaitBudget::for_subagent(config(8, Duration::from_secs(600)));
    wait_out(budget.decide(&rate_limited(None))).await;
    budget.record_submission_accepted();
    assert_eq!(budget.summary().unwrap().outcome, WaitOutcome::Recovered);
    wait_out(budget.decide(&rate_limited(None))).await;
    assert_eq!(budget.summary().unwrap().outcome, WaitOutcome::Unresolved);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_wait_past_the_budget_stops_rather_than_truncating() {
    let mut budget = RateLimitWaitBudget::for_subagent(config(8, Duration::from_secs(35)));
    wait_out(budget.decide(&rate_limited(Some(25)))).await;
    assert_eq!(
        budget.decide(&rate_limited(Some(25))),
        RateLimitWaitDecision::BudgetSpent {
            attempts: 1,
            limit: BudgetLimit::TotalWait,
        }
    );
}

#[test]
fn main_sessions_disabled_configs_and_non_429_failures_never_wait() {
    let mut main_session = RateLimitWaitBudget::for_main_session();
    assert_eq!(
        main_session.decide(&rate_limited(Some(1))),
        RateLimitWaitDecision::Disabled
    );

    let mut disabled = RateLimitWaitBudget::for_subagent(config(0, Duration::from_secs(150)));
    assert_eq!(
        disabled.decide(&rate_limited(Some(1))),
        RateLimitWaitDecision::Disabled
    );
    assert!(
        !disabled.can_wait(),
        "no request clone is needed when waiting is off"
    );

    let mut subagent = RateLimitWaitBudget::for_subagent(config(2, Duration::from_secs(600)));
    assert_eq!(
        subagent.decide(&failure(SamplingErrorKind::Api, None)),
        RateLimitWaitDecision::NotRateLimited
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn running_out_of_attempts_stops_the_waiting_and_names_that_cause() {
    let mut budget = RateLimitWaitBudget::for_subagent(config(2, Duration::from_secs(600)));

    for _ in 0..2 {
        let decision = budget.decide(&rate_limited(None));
        wait_out(decision).await;
    }

    let spent = budget.decide(&rate_limited(None));
    assert_eq!(
        spent,
        RateLimitWaitDecision::BudgetSpent {
            attempts: 2,
            limit: BudgetLimit::Attempts,
        }
    );
    assert_eq!(budget.summary().unwrap().outcome, WaitOutcome::BudgetSpent);
}

#[test]
fn budget_limit_cause_strings_are_stable() {
    assert_eq!(BudgetLimit::Attempts.as_str(), "attempts_spent");
    assert_eq!(BudgetLimit::TotalWait.as_str(), "deadline_spent");
}

#[test]
fn default_attempts_ladder_exhausts_exactly_at_the_budget() {
    let cap_ms = fuigo_sampler::MAX_RETRY_BACKOFF.as_millis() as u64;
    // Mirrors `retry_backoff_with_jitter`'s pre-jitter base (2s doubling, capped); the 2s base is pinned by the sampler's own backoff test
    let ladder: Duration = (1..=RateLimitWaitConfig::DEFAULT_MAX_ATTEMPTS)
        .map(|attempt| {
            let base_ms = 2000u64
                .checked_shl(attempt - 1)
                .unwrap_or(u64::MAX)
                .min(cap_ms);
            Duration::from_millis(base_ms)
        })
        .sum();
    assert_eq!(
        ladder,
        RateLimitWaitConfig::DEFAULT_MAX_TOTAL_WAIT,
        "attempts default, backoff ladder, and cumulative-wait budget must move together"
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn summary_reports_waits_and_the_recovered_or_unresolved_outcome() {
    let mut budget = RateLimitWaitBudget::for_subagent(config(4, Duration::from_secs(600)));
    assert_eq!(budget.summary(), None);

    let mut waited = Duration::ZERO;
    for _ in 0..2 {
        waited += wait_out(budget.decide(&rate_limited(None))).await;
    }
    assert_eq!(
        budget.summary(),
        Some(RateLimitWaitSummary {
            attempts: 2,
            total_waited: waited,
            outcome: WaitOutcome::Unresolved,
        })
    );

    budget.record_submission_accepted();
    assert_eq!(budget.summary().unwrap().outcome, WaitOutcome::Recovered);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn drop_reports_a_telemetry_row_only_when_the_turn_waited() {
    let quiet = RateLimitWaitBudget::for_subagent(config(4, Duration::from_secs(600)));
    assert!(quiet.telemetry_event().is_none());

    let mut budget = RateLimitWaitBudget::for_subagent(config(4, Duration::from_secs(600)));
    for _ in 0..2 {
        wait_out(budget.decide(&rate_limited(None))).await;
    }
    budget.record_submission_accepted();

    let event = budget
        .telemetry_event()
        .expect("a turn that waited must report one row");
    assert_eq!(event.attempts, 2);
    assert_eq!(event.max_attempts, 4);
    assert_eq!(event.outcome, RateLimitWaitOutcome::Recovered);
}

/// A subagent never resubmits a coded Flux refusal inside the wait it states: the wait is kept in full, and one
/// past the turn's budget ends the turn. The same refusal with no code keeps the capped wait.
#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn a_coded_flux_refusal_waits_its_stated_time_or_stops() {
    let refusal = |field: &str, code: &str, secs: u64| SamplingErrorInfo {
        upstream_details: fuigo_sampling_types::error::UpstreamError {
            flux_routed: true,
            retry_after_s: Some(secs),
            ..Default::default()
        }
        .with_body(
            429,
            serde_json::json!({"error": {"message": "Not now.", field: code}})
                .to_string()
                .as_bytes(),
        ),
        ..rate_limited(Some(secs.min(120)))
    };
    let decide = |error: &SamplingErrorInfo| {
        RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default()).decide(error)
    };
    for code in ["recent_stops", "too_many_home_replies"] {
        assert_eq!(
            decide(&refusal("code", code, 120)),
            RateLimitWaitDecision::Wait {
                attempt: 1,
                backoff: Duration::from_secs(120)
            },
            "{code}"
        );
        assert_eq!(
            decide(&refusal("code", code, 300)),
            RateLimitWaitDecision::BudgetSpent {
                attempts: 0,
                limit: BudgetLimit::TotalWait
            },
            "{code}"
        );
        let RateLimitWaitDecision::Wait { backoff, .. } = decide(&refusal("error", code, 120))
        else {
            panic!("{code}: a plain 429 waits");
        };
        assert!(
            backoff <= fuigo_sampler::MAX_RETRY_BACKOFF.mul_f32(1.2),
            "{code}: {backoff:?}"
        );
    }
}

fn coded_wait(code: &str, secs: u64) -> SamplingErrorInfo {
    SamplingErrorInfo {
        upstream_details: fuigo_sampling_types::error::UpstreamError {
            flux_routed: true,
            retry_after_s: Some(secs),
            ..Default::default()
        }
        .with_body(
            429,
            serde_json::json!({"error": {"message": "Not now.", "code": code}})
                .to_string()
                .as_bytes(),
        ),
        ..rate_limited(Some(secs.min(120)))
    }
}

/// A subagent of a capped session: stated waits in a row with no answer between may total 90 s; the next one that would
/// pass it ends the turn. The 150 s budget stays as it was.
#[test]
fn a_capped_subagent_stops_a_second_coded_wait_that_passes_90_seconds() {
    let mut budget =
        RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default()).with_stated_cap(true);
    assert_eq!(
        budget.decide(&coded_wait("recent_stops", 60)),
        RateLimitWaitDecision::Wait {
            attempt: 1,
            backoff: Duration::from_secs(60)
        }
    );
    assert_eq!(
        budget.decide(&coded_wait("recent_stops", 60)),
        RateLimitWaitDecision::BudgetSpent {
            attempts: 1,
            limit: BudgetLimit::TotalWait
        }
    );
}

#[test]
fn an_answer_between_coded_waits_restarts_the_90_second_cap() {
    let mut budget =
        RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default()).with_stated_cap(true);
    for attempt in 1..=2 {
        assert_eq!(
            budget.decide(&coded_wait("recent_stops", 60)),
            RateLimitWaitDecision::Wait {
                attempt,
                backoff: Duration::from_secs(60)
            },
            "attempt {attempt}"
        );
        budget.record_submission_accepted();
    }
    // 90 exactly fits
    let mut budget =
        RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default()).with_stated_cap(true);
    assert!(matches!(
        budget.decide(&coded_wait("recent_stops", 90)),
        RateLimitWaitDecision::Wait { .. }
    ));
}

/// A provider's own rate-limit wait counts too, though it is the usual jittered backoff, not a stated wait.
#[test]
fn provider_rate_limited_waits_count_toward_the_90_seconds() {
    let mut budget =
        RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default()).with_stated_cap(true);
    let mut waited = Duration::ZERO;
    let spent = loop {
        match budget.decide(&coded_wait("provider_rate_limited", 60)) {
            RateLimitWaitDecision::Wait { backoff, .. } => waited += backoff,
            other => break other,
        }
    };
    assert!(waited <= Duration::from_secs(90), "{waited:?}");
    assert!(
        matches!(
            spent,
            RateLimitWaitDecision::BudgetSpent {
                limit: BudgetLimit::TotalWait,
                ..
            }
        ),
        "{spent:?}"
    );
}

/// With no code, or in a session that is not capped, nothing changes: waits run to the 150 s budget.
#[test]
fn codeless_and_uncapped_waits_keep_the_150_second_budget() {
    let mut capped =
        RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default()).with_stated_cap(true);
    let mut waited = Duration::ZERO;
    // Each is MAX_RETRY_BACKOFF (30 s) ±20%, so four total 96 to 144 s: past 90, inside 150
    for _ in 0..4 {
        let RateLimitWaitDecision::Wait { backoff, .. } = capped.decide(&rate_limited(Some(60)))
        else {
            panic!("a codeless wait inside 150 s is taken, capped session or not");
        };
        waited += backoff;
    }
    assert!(waited > Duration::from_secs(90), "{waited:?}");
    let mut uncapped = RateLimitWaitBudget::for_subagent(RateLimitWaitConfig::default());
    for attempt in 1..=2 {
        assert_eq!(
            uncapped.decide(&coded_wait("recent_stops", 60)),
            RateLimitWaitDecision::Wait {
                attempt,
                backoff: Duration::from_secs(60)
            }
        );
    }
}

#[test]
fn only_our_own_terminal_screen_keeps_uncapped_waits() {
    use super::super::sampler_turn::client_caps_stated_waits as caps;
    use fuigo_workspace::permission::ClientType::*;
    assert!(!caps(FuigoPager) && !caps(FuigoTUI));
    for client in [Generic, FuigoWeb, Nebula, Extension, Desktop] {
        assert!(caps(client), "{client:?}");
    }
}
