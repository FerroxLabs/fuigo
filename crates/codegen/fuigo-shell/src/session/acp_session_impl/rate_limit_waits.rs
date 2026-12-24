//! Per-turn 429 waiting for subagent submissions; main sessions never wait.

use std::time::Duration;

use fuigo_sampler::{SamplingErrorInfo, SamplingErrorKind};
use fuigo_telemetry::events::{RateLimitWaitOutcome as ReportedOutcome, SubagentRateLimitWaited};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RateLimitWaitConfig {
    pub(crate) max_attempts: u32,
    pub(crate) max_total_wait: Duration,
}

impl Default for RateLimitWaitConfig {
    fn default() -> Self {
        Self {
            max_attempts: Self::DEFAULT_MAX_ATTEMPTS,
            max_total_wait: Self::DEFAULT_MAX_TOTAL_WAIT,
        }
    }
}

impl RateLimitWaitConfig {
    /// Default subagent 429 wait attempts; `0` disables waiting.
    pub(crate) const DEFAULT_MAX_ATTEMPTS: u32 = 8;
    /// Hard cap on a configured value.
    pub(crate) const MAX_ATTEMPTS_CAP: u32 = 32;
    /// Per-turn cumulative-wait budget (sum of backoffs); not a user knob.
    /// Coupled to [`Self::DEFAULT_MAX_ATTEMPTS`] so both exhaust together (see the coupling test).
    pub(crate) const DEFAULT_MAX_TOTAL_WAIT: Duration = Duration::from_secs(150);

    /// Resolved attempts (clamped to the cap) with the fixed default budget.
    pub(crate) fn with_max_attempts(max_attempts: u32) -> Self {
        Self {
            max_attempts: max_attempts.min(Self::MAX_ATTEMPTS_CAP),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RateLimitWaitDecision {
    /// `attempt` is 1-indexed within the turn.
    Wait {
        attempt: u32,
        backoff: Duration,
    },
    Disabled,
    NotRateLimited,
    BudgetSpent {
        attempts: u32,
        limit: BudgetLimit,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetLimit {
    Attempts,
    TotalWait,
}

impl BudgetLimit {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Attempts => "attempts_spent",
            Self::TotalWait => "deadline_spent",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RateLimitWaitSummary {
    attempts: u32,
    total_waited: Duration,
    outcome: WaitOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitOutcome {
    Recovered,
    BudgetSpent,
    /// The turn ended mid-wait: cancelled, or failed for another reason.
    Unresolved,
}

/// One `process_conversation_turn`'s rate-limit budget, shared across that turn's model round-trips.
/// Bounds cumulative pause time, not wall-clock.
pub(crate) struct RateLimitWaitBudget {
    state: Option<BudgetState>,
}

struct BudgetState {
    config: RateLimitWaitConfig,
    /// Set for a subagent of a capped session: most of the refusals' own stated waits, in a row with no answer.
    stated_cap: Option<Duration>,
    stated_waited: Duration,
    attempts: u32,
    total_waited: Duration,
    outcome: WaitOutcome,
}

impl RateLimitWaitBudget {
    fn for_main_session() -> Self {
        Self { state: None }
    }

    fn for_subagent(config: RateLimitWaitConfig) -> Self {
        Self {
            state: (config.max_attempts > 0).then_some(BudgetState {
                config,
                stated_cap: None,
                stated_waited: Duration::ZERO,
                attempts: 0,
                total_waited: Duration::ZERO,
                outcome: WaitOutcome::Unresolved,
            }),
        }
    }

    /// Cap the stated waits of coded refusals (the codeless 150 s budget is untouched).
    pub(crate) fn with_stated_cap(mut self, capped: bool) -> Self {
        if let Some(state) = self.state.as_mut().filter(|_| capped) {
            state.stated_cap = Some(fuigo_sampling_types::refusal::STATED_WAIT_CAP);
        }
        self
    }

    pub(crate) fn can_wait(&self) -> bool {
        self.state.is_some()
    }

    #[cfg(test)]
    pub(crate) fn attempts_used(&self) -> u32 {
        self.state.as_ref().map_or(0, |state| state.attempts)
    }

    pub(crate) fn max_attempts(&self) -> u32 {
        self.state
            .as_ref()
            .map_or(0, |state| state.config.max_attempts)
    }

    pub(crate) fn decide(&mut self, error: &SamplingErrorInfo) -> RateLimitWaitDecision {
        let Some(state) = self.state.as_mut() else {
            return RateLimitWaitDecision::Disabled;
        };
        if error.upstream().classification().is_terminal()
            || !matches!(error.kind, SamplingErrorKind::RateLimited)
        {
            return RateLimitWaitDecision::NotRateLimited;
        }
        state.decide_rate_limited(
            error.retry_after_secs,
            fuigo_sampling_types::refusal::stated_wait(&error.upstream()),
            fuigo_sampling_types::refusal::capped_wait(&error.upstream()).is_some(),
        )
    }

    pub(crate) fn record_submission_accepted(&mut self) {
        if let Some(state) = self.state.as_mut()
            && state.attempts > 0
        {
            state.outcome = WaitOutcome::Recovered;
        }
        // Runs only when a call came back with its answer, never for one that ended in a refusal
        if let Some(state) = self.state.as_mut() {
            state.stated_waited = Duration::ZERO;
        }
    }

    fn summary(&self) -> Option<RateLimitWaitSummary> {
        let state = self.state.as_ref().filter(|state| state.attempts > 0)?;
        Some(RateLimitWaitSummary {
            attempts: state.attempts,
            total_waited: state.total_waited,
            outcome: state.outcome,
        })
    }

    /// The telemetry row for this turn's waiting, or `None` when it never waited.
    fn telemetry_event(&self) -> Option<SubagentRateLimitWaited> {
        let summary = self.summary()?;
        let config = self.state.as_ref().map(|s| s.config)?;
        Some(SubagentRateLimitWaited {
            attempts: summary.attempts,
            max_attempts: config.max_attempts,
            // Sum of planned backoffs; on cancel (`Unresolved`) mid-wait this can overstate wall-clock by up to one backoff
            waited_ms: summary.total_waited.as_millis() as u64,
            budget_ms: config.max_total_wait.as_millis() as u64,
            outcome: match summary.outcome {
                WaitOutcome::Recovered => ReportedOutcome::Recovered,
                WaitOutcome::BudgetSpent => ReportedOutcome::BudgetSpent,
                WaitOutcome::Unresolved => ReportedOutcome::Unresolved,
            },
        })
    }
}

impl super::SessionActor {
    pub(crate) fn rate_limit_wait_budget(
        &self,
        sampler_rate_limit_retry_threshold: Option<u32>,
    ) -> RateLimitWaitBudget {
        if self.startup_hints.is_subagent {
            let config = if let Some(rate_limit_retry_threshold) =
                sampler_rate_limit_retry_threshold
            {
                tracing::info!(
                    rate_limit_retry_threshold,
                    "disabling the subagent rate-limit wait loop because the sampler owns 429 retries"
                );
                RateLimitWaitConfig::with_max_attempts(0)
            } else {
                self.rate_limit_waits
            };
            let capped = self
                .refusal_prompt
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .wait_capped;
            RateLimitWaitBudget::for_subagent(config).with_stated_cap(capped)
        } else {
            RateLimitWaitBudget::for_main_session()
        }
    }
}

impl BudgetState {
    /// `stated` is a coded Flux refusal's own wait: kept in full, so no resubmit lands inside it.
    fn decide_rate_limited(
        &mut self,
        retry_after_secs: Option<u64>,
        stated: Option<Duration>,
        counted: bool,
    ) -> RateLimitWaitDecision {
        if self.attempts >= self.config.max_attempts {
            self.outcome = WaitOutcome::BudgetSpent;
            return RateLimitWaitDecision::BudgetSpent {
                attempts: self.attempts,
                limit: BudgetLimit::Attempts,
            };
        }
        let attempt = self.attempts + 1;
        let wait = stated
            .unwrap_or_else(|| fuigo_sampler::retry_after_or_backoff(attempt, retry_after_secs));
        // An over-budget wait stops rather than truncating, which would resubmit before the server's window clears
        if self.total_waited + wait > self.config.max_total_wait {
            self.outcome = WaitOutcome::BudgetSpent;
            return RateLimitWaitDecision::BudgetSpent {
                attempts: self.attempts,
                limit: BudgetLimit::TotalWait,
            };
        }
        if let Some(cap) = self.stated_cap
            && counted
            && self.stated_waited + wait > cap
        {
            self.outcome = WaitOutcome::BudgetSpent;
            return RateLimitWaitDecision::BudgetSpent {
                attempts: self.attempts,
                limit: BudgetLimit::TotalWait,
            };
        }
        if counted {
            self.stated_waited += wait;
        }
        self.attempts = attempt;
        self.total_waited += wait;
        // A fresh wait re-opens the turn: a submit accepted earlier flipped the outcome to Recovered
        // A cancel during this wait is Unresolved, not Recovered
        self.outcome = WaitOutcome::Unresolved;
        RateLimitWaitDecision::Wait {
            attempt,
            backoff: wait,
        }
    }
}

/// Reported from `Drop` so a cancel (task abort) still records its waits.
impl Drop for RateLimitWaitBudget {
    fn drop(&mut self) {
        if let Some(event) = self.telemetry_event() {
            fuigo_telemetry::session_ctx::log_event(event);
        }
    }
}

#[cfg(test)]
#[path = "rate_limit_waits_tests.rs"]
mod tests;
