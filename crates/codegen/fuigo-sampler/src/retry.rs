use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use fuigo_sampling_types::{
    ApiBackend, EmptyReason, OutputRetries, RequestPurpose, SamplingError, is_retryable_api_status,
};

pub const RATE_LIMIT_RETRY_THRESHOLD: u32 = 2;

pub const RATE_LIMIT_RETRY_DISABLED: u32 = 1;

pub const DEFAULT_MAX_RETRIES: u32 = 15;

pub const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

pub const TRANSPORT_REBUILD_BACKOFF: Duration = Duration::from_millis(200);

/// Fixed wait before resending a request whose response came back empty.
/// An empty response is a completed stream, not a transport fault: the doubling ladder only buys minutes of silence and repeated prompt billing.
pub const EMPTY_RESPONSE_RETRY_BACKOFF: Duration = Duration::from_secs(2);

/// Attempt cap (the original plus resends) for the empty replies of one request: at most
/// two resends, whether a reply carried reasoning or was fully empty, and whether or not
/// the kinds are mixed. One budget for every empty reply keeps the announced denominator
/// stable across a request; splitting it announced "(1/2)" and then "(2/3)".
pub const EMPTY_RESPONSE_MAX_ATTEMPTS: u32 = 3;

/// Attempt cap for a reply that stopped after reasoning alone (think-only): five resends of the unchanged request.
/// Measured on qwen3 under ollama, each think-only attempt is an independent ~50% draw, so plain resends recover the turn.
/// This is its own budget, not capped by the configured one (`FUIGO_MAX_RETRIES`, `max_retries`), with one exception:
/// a configured budget of 0 (resends disabled) still turns think-only resends off.
pub const THINK_ONLY_MAX_ATTEMPTS: u32 = 6;

/// Wall-clock cap, from the first think-only reply, on the think-only resends past [`EMPTY_RESPONSE_MAX_ATTEMPTS`].
/// Once it is spent the turn ends with the think-only error instead of using the remaining attempts.
pub const THINK_ONLY_EXTRA_RESEND_WINDOW: Duration = Duration::from_secs(180);

/// A resend must fit in the window from the first send, including the provider's full wait.
pub const RESEND_WINDOW: Duration = THINK_ONLY_EXTRA_RESEND_WINDOW;
pub(crate) const OVERLOAD_WINDOW: Duration = Duration::from_secs(360);

/// Whether the resend wait of `err` is held to [`RESEND_WINDOW`]: every wait but an empty reply's, which has its own caps and window.
/// The caller applies it only while no attempt of the call has streamed anything.
pub(crate) fn window_applies(err: &SamplingError) -> bool {
    !matches!(err, SamplingError::EmptyResponse { .. })
}

/// The attempt cap for an empty reply of `reason` on `backend`: [`THINK_ONLY_MAX_ATTEMPTS`] for a think-only reply on
/// Chat Completions (where local reasoning models such as qwen3 on ollama stop after thinking), else
/// [`EMPTY_RESPONSE_MAX_ATTEMPTS`], the cap [`classify_error`] applies to every empty reply.
pub fn empty_response_max_attempts(reason: EmptyReason, backend: &ApiBackend) -> u32 {
    match (reason, backend) {
        (EmptyReason::ReasoningOnly, ApiBackend::ChatCompletions) => THINK_ONLY_MAX_ATTEMPTS,
        _ => EMPTY_RESPONSE_MAX_ATTEMPTS,
    }
}

/// Attempt cap (the original plus the resend) for a model call that stalled: it is resent once.
/// Each stall costs the whole idle window, so a longer ladder would only stretch the wait.
pub const IDLE_TIMEOUT_MAX_ATTEMPTS: u32 = 2;

/// The attempt budget [`classify_error`] applies to `err`.
/// It is the configured `max_retries`, lowered to [`EMPTY_RESPONSE_MAX_ATTEMPTS`] for `SamplingError::EmptyResponse`.
/// A Flux refusal in `refusal::BOUNDED` is lowered to `refusal::BOUNDED_ATTEMPTS`.
/// Like `max_retries` it counts attempts including the original, so `Retrying` events report `attempt/effective`.
/// A lower configured budget (`FUIGO_MAX_RETRIES`, `max_retries`) always wins; the cap never raises it.
/// The one budget it does not bound is a think-only reply's on Chat Completions ([`THINK_ONLY_MAX_ATTEMPTS`]).
pub fn effective_max_retries(err: &SamplingError, max_retries: u32) -> u32 {
    match err {
        SamplingError::EmptyResponse { .. } => max_retries.min(EMPTY_RESPONSE_MAX_ATTEMPTS),
        SamplingError::IdleTimeout { .. } => max_retries.min(IDLE_TIMEOUT_MAX_ATTEMPTS),
        _ => fuigo_sampling_types::refusal::bounded_attempts(&err.upstream())
            .map_or(max_retries, |cap| max_retries.min(cap)),
    }
}

/// The denominator an empty-response `Retrying` event announces, given the resends
/// already recorded (this one included).
///
/// It is the reply's `cap` ([`empty_response_max_attempts`]), lowered to what the configured budget can still
/// fund: every resend of the request, of any kind, spends that shared budget, and an empty
/// reply is only resent while `total_resends + 1 < configured_max_retries`. Announcing the
/// bare cap after an earlier 503 retry, or under a lowered `FUIGO_MAX_RETRIES`, promises
/// attempts that cannot happen.
pub fn empty_response_announced_attempts(
    cap: u32,
    empty_resends_used: u32,
    total_resends_used: u32,
    configured_max_retries: u32,
) -> u32 {
    let fundable = configured_max_retries
        .saturating_sub(1)
        .saturating_sub(total_resends_used);
    cap.min(
        empty_resends_used
            .saturating_add(1)
            .saturating_add(fundable),
    )
}

pub(crate) fn resolve_max_retries_with_env(
    env_override: Option<&str>,
    model_max_retries: Option<u32>,
) -> u32 {
    env_override
        .and_then(|value| value.parse::<u32>().ok())
        .or(model_max_retries)
        .unwrap_or(DEFAULT_MAX_RETRIES)
}

pub fn resolve_max_retries(model_max_retries: Option<u32>) -> u32 {
    let env_override = std::env::var("FUIGO_MAX_RETRIES").ok();
    resolve_max_retries_with_env(env_override.as_deref(), model_max_retries)
}

/// A submission and a background compaction both inherit the step that started them.
#[derive(Clone, Default)]
pub struct StepSends {
    remaining: Option<Arc<AtomicU32>>,
    reserve: u32,
    pub(crate) cancel: CancellationToken,
}

tokio::task_local! {
    static STEP: RefCell<StepSends>;
}

impl StepSends {
    fn allowance(prior: u32) -> Option<Arc<AtomicU32>> {
        let limit = std::env::var("FUIGO_MAX_SENDS_PER_STEP")
            .ok()?
            .parse::<u32>()
            .ok()?;
        Some(Arc::new(AtomicU32::new(limit.max(1).saturating_sub(prior))))
    }

    pub fn run_turn<F: Future>(turn: F) -> impl Future<Output = F::Output> {
        Self::run(0, turn)
    }

    /// A compaction outside a turn. No answer follows, so the send a summary leaves free comes on top.
    pub fn run_compaction<F: Future>(compaction: F) -> impl Future<Output = F::Output> {
        Self::run(1, compaction)
    }

    fn run<F: Future>(extra: u32, turn: F) -> impl Future<Output = F::Output> {
        // A turn is large: held by value here, each wrapper adds its size again to the session thread's stack.
        let turn = Box::pin(turn);
        async move {
            let step = Self {
                remaining: Self::allowance(0),
                ..Self::default()
            };
            if let Some(remaining) = &step.remaining {
                remaining.fetch_add(extra, Ordering::Relaxed);
            }
            let _cancel = step
                .remaining
                .as_ref()
                .map(|_| step.cancel.clone().drop_guard());
            step.scope(turn).await
        }
    }

    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        STEP.scope(RefCell::new(self), Box::pin(future))
    }

    pub fn current() -> Self {
        STEP.try_with(|step| step.borrow().clone())
            .unwrap_or_default()
    }

    /// Optional work can reach dispatch after the foreground retry loop has planned its attempts.
    pub fn background(reserve: u32) -> Self {
        Self {
            reserve,
            ..Self::current()
        }
    }

    pub(crate) fn submission(prior: u32) -> Self {
        STEP.try_with(|step| {
            let step = step.borrow();
            Self {
                remaining: step.remaining.clone(),
                reserve: step.reserve,
                cancel: step.cancel.child_token(),
            }
        })
        .unwrap_or_else(|_| Self {
            remaining: Self::allowance(prior),
            ..Self::default()
        })
    }

    pub fn next_step() {
        // Replace the counter so a late prefire cannot debit the following step.
        STEP.with(|step| step.borrow_mut().remaining = Self::allowance(0));
    }

    pub(crate) fn remaining() -> Option<u32> {
        STEP.try_with(|step| {
            step.borrow()
                .remaining
                .as_ref()
                .map(|n| n.load(Ordering::Relaxed))
        })
        .ok()
        .flatten()
    }

    pub fn exhausted() -> bool {
        Self::remaining() == Some(0)
    }

    pub fn can_resend(output: &OutputRetries) -> bool {
        output.remaining() != Some(0) && !Self::exhausted()
    }

    pub fn summary_room() -> u32 {
        Self::remaining().unwrap_or(u32::MAX).saturating_sub(1)
    }

    pub(crate) fn charge(purpose: RequestPurpose) -> Result<(), SamplingError> {
        let reserve = match purpose {
            RequestPurpose::Compaction => 1,
            RequestPurpose::Memory
            | RequestPurpose::Verification
            | RequestPurpose::Work
            | RequestPurpose::Completion
            | RequestPurpose::Unknown => 0,
            _ => return Ok(()),
        };
        let step = Self::current();
        if step.cancel.is_cancelled() {
            return Err(SamplingError::Cancelled);
        }
        if let Some(remaining) = step.remaining {
            let reserve = reserve.max(step.reserve);
            remaining
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n > reserve).then(|| n - 1)
                })
                .map_err(|_| SamplingError::Cancelled)?;
        }
        Ok(())
    }
}

pub fn doom_loop_backoff(retry_count: u32) -> Duration {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

    let mut hasher = std::hash::DefaultHasher::new();
    JITTER_SEQ.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    retry_count.hash(&mut hasher);
    Duration::from_millis(hasher.finish() % 251)
}

pub fn retry_backoff_with_jitter(retry_count: u32) -> Duration {
    let shift = retry_count.saturating_sub(1);
    let base_ms = 2000u64
        .checked_shl(shift)
        .unwrap_or(u64::MAX)
        .min(MAX_RETRY_BACKOFF.as_millis() as u64);
    jitter_backoff(Duration::from_millis(base_ms))
}

pub fn jitter_backoff(base: Duration) -> Duration {
    use std::hash::{Hash, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static JITTER_SEQ: AtomicU64 = AtomicU64::new(0);

    let base_ms = base.as_millis() as u64;
    let jitter_range = base_ms / 5;
    let mut hasher = std::hash::DefaultHasher::new();
    JITTER_SEQ.fetch_add(1, Ordering::Relaxed).hash(&mut hasher);
    std::thread::current().id().hash(&mut hasher);
    let jitter = hasher.finish() % (jitter_range * 2 + 1);
    Duration::from_millis(base_ms - jitter_range + jitter)
}

pub fn retry_after_or_backoff(attempt: u32, retry_after_secs: Option<u64>) -> Duration {
    match retry_after_secs.filter(|secs| *secs > 0) {
        Some(secs) => jitter_backoff(Duration::from_secs(secs).min(MAX_RETRY_BACKOFF)),
        None => retry_backoff_with_jitter(attempt),
    }
}

pub fn overload_retry_after(
    upstream: &fuigo_sampling_types::error::UpstreamError,
    retry_after_secs: Option<u64>,
) -> Option<Duration> {
    retry_after_secs
        .or(upstream.limit_retry_after_s)
        .or(upstream.retry_after_s)
        .filter(|secs| *secs > 0)
        .map(|secs| Duration::from_secs(secs.min(crate::client::MAX_RETRY_AFTER_SECS)))
}

/// Called after the last retry, including the session's wait budget.
pub fn limit_hit(
    error: &crate::SamplingErrorInfo,
    provider: &str,
    model: &str,
) -> Option<fuigo_sampling_types::limit::LimitHit> {
    use fuigo_sampling_types::{
        limit::{LimitHit, LimitKind},
        refusal::Action,
    };
    let upstream = error.upstream();
    let class = upstream.classification();
    let kind = match class.action {
        // An unclassified Flux 429 also pauses the prompt. It carries no evidence of a usage cap.
        Action::Pause if upstream.resets_at.is_none() => LimitKind::Rate,
        Action::Pause => LimitKind::Usage,
        Action::Stop
            if matches!(
                class.reason.as_str(),
                "accountCeiling"
                    | "keyBudget"
                    | "keyLifetime"
                    | "keyTokens"
                    | "botBudget"
                    | "planAllowance"
                    | "freeCap"
                    | "freeCredit"
                    | "requestCap"
                    | "planCap"
                    | "credit"
                    | "spendCap"
                    | "hourly"
            ) =>
        {
            LimitKind::Usage
        }
        Action::Stop
            if class.reason == "fluxStop"
                && upstream
                    .codes
                    .iter()
                    .any(|code| code == "free_tier_exhausted") =>
        {
            LimitKind::Usage
        }
        Action::Stop => return None,
        _ if error.kind == crate::SamplingErrorKind::RateLimited => LimitKind::Rate,
        _ => return None,
    };
    // retry_after_secs also includes token-bucket refills. Only the upstream envelope identifies Retry-After.
    let reset_at = upstream
        .resets_at
        .as_deref()
        .filter(|_| upstream.flux_routed)
        .and_then(|date| date.parse::<chrono::DateTime<chrono::Utc>>().ok())
        .or_else(|| {
            chrono::Utc::now().checked_add_signed(chrono::Duration::try_seconds(
                upstream
                    .limit_retry_after_s
                    .or(upstream.retry_after_s)?
                    .try_into()
                    .ok()?,
            )?)
        });
    Some(LimitHit {
        kind,
        reset_at,
        provider_id: provider.into(),
        model_id: model.into(),
    })
}

#[derive(Debug)]
pub enum RetryDecision {
    Retry {
        backoff: Duration,
    },

    RetryWithBackoff {
        backoff: Duration,
        is_rate_limited: bool,
    },

    RetryWithImageStrip,

    RetryWithClientRebuild {
        backoff: Duration,
    },

    EmitToSession(SamplingError),

    Fatal(SamplingError),
}

/// The attempt cap for a 429: the lower of `max_retries` and the rate-limit threshold, which Flux's
/// `provider_rate_limited` raises to `BOUNDED_ATTEMPTS` unless rate-limit retries are off.
pub fn rate_limit_attempts(
    err: &SamplingError,
    max_retries: u32,
    rate_limit_threshold: u32,
) -> u32 {
    let busy_home_waits = fuigo_sampling_types::refusal::named_code(&err.upstream())
        == Some("cloud_home_busy")
        && fuigo_sampling_types::refusal::stated_wait(&err.upstream()).is_some();
    let threshold = if rate_limit_threshold > RATE_LIMIT_RETRY_DISABLED
        && (busy_home_waits
            || fuigo_sampling_types::refusal::named_code(&err.upstream())
                == Some("provider_rate_limited"))
    {
        // Never lowers a count the user raised.
        rate_limit_threshold.max(fuigo_sampling_types::refusal::BOUNDED_ATTEMPTS)
    } else {
        rate_limit_threshold
    };
    max_retries.min(threshold)
}

pub fn classify_error(
    err: &SamplingError,
    retry_count: u32,
    max_retries: u32,
    rate_limit_threshold: u32,
) -> RetryDecision {
    if err.forbids_resubmit() && !err.is_fixed_by_image_strip() {
        return RetryDecision::Fatal(clone_error(err));
    }
    if err.is_auth_error() {
        return RetryDecision::EmitToSession(clone_error(err));
    }
    if err.is_terminal_refusal() {
        return RetryDecision::Fatal(clone_error(err));
    }
    if err.is_encrypted_content_error() {
        return RetryDecision::EmitToSession(clone_error(err));
    }
    if max_retries == 0 {
        return RetryDecision::Fatal(clone_error(err));
    }

    // Token overflows fail fast via the retry veto below; byte-coded rejections (413 or a byte-size code) strip images and retry
    if err.is_fixed_by_image_strip() {
        return RetryDecision::RetryWithImageStrip;
    }

    if err.is_context_length_error() {
        return RetryDecision::Fatal(clone_error(err));
    }

    if matches!(err, SamplingError::DoomLoopDetected { .. }) {
        return RetryDecision::Retry {
            backoff: doom_loop_backoff(retry_count + 1),
        };
    }

    // An empty response resends the byte-identical request, which rarely answers differently
    // Capped low with a fixed short backoff, never the 30 s ladder: that was a five-minute silent storm billed per attempt
    if matches!(err, SamplingError::EmptyResponse { .. }) {
        if retry_count + 1 >= effective_max_retries(err, max_retries) {
            return RetryDecision::Fatal(clone_error(err));
        }
        return RetryDecision::Retry {
            backoff: EMPTY_RESPONSE_RETRY_BACKOFF,
        };
    }

    // A call that stalled mid-stream is resent once on a rebuilt client (the connection that went quiet is not reused)
    if matches!(err, SamplingError::IdleTimeout { .. }) {
        if retry_count + 1 >= effective_max_retries(err, max_retries) {
            return RetryDecision::Fatal(clone_error(err));
        }
        return RetryDecision::RetryWithClientRebuild {
            backoff: jitter_backoff(TRANSPORT_REBUILD_BACKOFF),
        };
    }

    if err.is_rate_limited() {
        let next_attempt = retry_count + 1;
        // Flux expects `provider_rate_limited` to clear within its Retry-After, so it gets a few tries
        // unless rate-limit retries were turned off.
        if next_attempt >= rate_limit_attempts(err, max_retries, rate_limit_threshold) {
            return RetryDecision::Fatal(clone_error(err));
        }
        // `> 0` is a floor, not a formality: a zero backoff here is an
        // immediate re-dispatch against a provider that just rate-limited us,
        // repeated to `rate_limit_threshold`. `Retry-After: 0` is the shape
        // that reaches this. `retry_after_or_backoff` filters the same way; the
        // raw value is kept (not jittered or capped at `MAX_RETRY_BACKOFF`)
        // because a rate limit's server-stated wait must be honoured in full.
        let backoff = fuigo_sampling_types::refusal::stated_wait(&err.upstream())
            .or_else(|| {
                err.retry_after()
                    .filter(|secs| *secs > 0)
                    .map(Duration::from_secs)
            })
            .unwrap_or_else(|| retry_backoff_with_jitter(next_attempt));
        return RetryDecision::RetryWithBackoff {
            backoff,
            is_rate_limited: true,
        };
    }

    if err.is_retryable() {
        let next_attempt = retry_count + 1;
        if next_attempt >= effective_max_retries(err, max_retries) {
            return RetryDecision::Fatal(clone_error(err));
        }
        let wait = || {
            let upstream = err.upstream();
            if err.is_overloaded() {
                return overload_retry_after(&upstream, err.retry_after())
                    .unwrap_or_else(|| retry_backoff_with_jitter(next_attempt));
            }
            fuigo_sampling_types::refusal::stated_wait(&upstream)
                .unwrap_or_else(|| retry_after_or_backoff(next_attempt, err.retry_after()))
        };
        if next_attempt == 1 {
            let backoff = match err {
                SamplingError::Http(_) => jitter_backoff(TRANSPORT_REBUILD_BACKOFF),
                _ => wait(),
            };
            return RetryDecision::RetryWithClientRebuild { backoff };
        }
        return RetryDecision::Retry { backoff: wait() };
    }

    RetryDecision::Fatal(clone_error(err))
}

pub fn format_sampling_error(err: &SamplingError, retry_count: Option<u32>) -> String {
    let retry_prefix = match retry_count {
        Some(count) => format!("Request failed after {} retries. ", count),
        None => String::new(),
    };

    match err {
        SamplingError::Auth { message, .. } => {
            format!(
                "{}Authentication failed: {}. Please check your API key configuration.",
                retry_prefix, message
            )
        }
        SamplingError::InvalidConfiguration(msg) => {
            format!(
                "{}Invalid configuration: {}. Please check your model settings.",
                retry_prefix, msg
            )
        }
        SamplingError::ChatgptRouteClosed(_) | SamplingError::ChatgptSignInRefused(_) => {
            err.to_string()
        }
        SamplingError::MtlsConfiguration(msg) => {
            format!(
                "{}Invalid mTLS configuration: {}. Please check the model endpoint and certificate directory.",
                retry_prefix, msg
            )
        }

        SamplingError::Http(e) => {
            let mut details = Vec::new();
            if e.is_timeout() {
                details.push("timeout".to_string());
            }
            if e.is_connect() {
                details.push("connection failed".to_string());
            }
            if let Some(status) = e.status() {
                details.push(format!("status {}", status));
            }
            if let Some(url) = e.url() {
                details.push(format!("url: {}", url));
            }
            let detail_str = if details.is_empty() {
                e.to_string()
            } else {
                format!("{} ({})", e, details.join(", "))
            };
            format!(
                "{}HTTP request failed: {}. This may be a network issue or the API endpoint may be unavailable.",
                retry_prefix, detail_str
            )
        }
        SamplingError::Serialization(e) => {
            format!(
                "{}Failed to parse API response at line {} column {}: {}. This indicates an unexpected response format from the server.",
                retry_prefix,
                e.line(),
                e.column(),
                e
            )
        }
        SamplingError::Api {
            status, message, ..
        } => {
            let status_hint = match status.as_u16() {
                400 => " (bad request - check your input)",
                401 | 403 => " (authentication issue - check your API key)",
                404 => " (endpoint not found - check model configuration)",
                413 => " (request too large - try /compact or start new session)",
                429 => " (rate limited - please wait and retry)",
                500 => " (server internal error)",
                _ if is_retryable_api_status(*status) => " (server unavailable - please retry)",
                _ => "",
            };
            format!(
                "{}API error (HTTP {}{}): {}",
                retry_prefix,
                status.as_u16(),
                status_hint,
                message
            )
        }
        SamplingError::EventStreamError(msg) => {
            format!(
                "{}Event stream error: {}. The connection to the server was interrupted.",
                retry_prefix, msg
            )
        }
        SamplingError::StreamError {
            error_type,
            message,
            ..
        } => {
            format!(
                "{}Server stream error ({}): {}. The server encountered an error while streaming the response.",
                retry_prefix, error_type, message
            )
        }
        SamplingError::IdleTimeout { elapsed_secs } => {
            format!(
                "{}Model stopped responding after {}s. The model may be overloaded or stuck. Try again or use a different model.",
                retry_prefix, elapsed_secs
            )
        }
        SamplingError::EmptyResponse { context } => {
            format!(
                "{}Empty response from model ({}): model={}, had_reasoning={}, finish_reason={}, completion_tokens={}",
                retry_prefix,
                context.reason,
                context.model,
                context.had_reasoning,
                context.finish_reason_str(),
                context.completion_tokens.unwrap_or(0),
            )
        }
        SamplingError::MaxTokensTruncation => {
            format!("{}Response truncated by max_tokens.", retry_prefix)
        }
        SamplingError::DoomLoopDetected { triggers, .. } => {
            format!(
                "{}Server detected a reasoning loop ({}); resampling the response.",
                retry_prefix,
                triggers.join(", ")
            )
        }
        SamplingError::Cancelled => format!("{}Request cancelled.", retry_prefix),
    }
}

/// `err` ended because its next stated wait would pass the session's cap: the same error, final.
pub(crate) fn wait_over_error(err: &SamplingError) -> SamplingError {
    let mut ended = clone_error(err);
    match &mut ended {
        SamplingError::Api {
            upstream_details, ..
        } => {
            *upstream_details =
                fuigo_sampling_types::refusal::end_wait_over(std::mem::take(upstream_details))
        }
        SamplingError::StreamError { upstream, .. } => {
            *upstream = fuigo_sampling_types::refusal::end_wait_over(std::mem::take(upstream))
        }
        _ => {}
    }
    ended
}

pub(crate) fn clone_error(err: &SamplingError) -> SamplingError {
    match err {
        SamplingError::Auth {
            message,
            credential,
            status,
            upstream,
        } => SamplingError::Auth {
            message: message.clone(),
            credential: *credential,
            status: *status,
            upstream: upstream.clone(),
        },
        SamplingError::InvalidConfiguration(msg) => SamplingError::InvalidConfiguration(msg),
        SamplingError::ChatgptRouteClosed(status) => SamplingError::ChatgptRouteClosed(*status),
        SamplingError::ChatgptSignInRefused(status) => SamplingError::ChatgptSignInRefused(*status),
        SamplingError::MtlsConfiguration(msg) => SamplingError::MtlsConfiguration(msg.clone()),
        SamplingError::Http(e) => SamplingError::EventStreamError(e.to_string()),
        SamplingError::Serialization(e) => SamplingError::serialization_message(e),
        SamplingError::Api {
            status,
            message,
            model_metadata,
            retry_after_secs,
            should_retry,
            error_code,
            upstream_state,
            upstream_type,
            upstream_details,
        } => SamplingError::Api {
            status: *status,
            message: message.clone(),
            model_metadata: model_metadata.clone(),
            retry_after_secs: *retry_after_secs,
            should_retry: *should_retry,
            error_code: error_code.clone(),
            upstream_state: upstream_state.clone(),
            upstream_type: upstream_type.clone(),
            upstream_details: upstream_details.clone(),
        },
        SamplingError::EventStreamError(msg) => SamplingError::EventStreamError(msg.clone()),
        SamplingError::StreamError {
            error_type,
            message,
            code,
            upstream,
        } => SamplingError::StreamError {
            upstream: upstream.clone(),
            error_type: error_type.clone(),
            message: message.clone(),
            code: code.clone(),
        },
        SamplingError::IdleTimeout { elapsed_secs } => SamplingError::IdleTimeout {
            elapsed_secs: *elapsed_secs,
        },
        SamplingError::EmptyResponse { context } => SamplingError::EmptyResponse {
            context: context.clone(),
        },
        SamplingError::MaxTokensTruncation => SamplingError::MaxTokensTruncation,
        SamplingError::DoomLoopDetected {
            triggers,
            aborted_at_chunk,
        } => SamplingError::DoomLoopDetected {
            triggers: triggers.clone(),
            aborted_at_chunk: *aborted_at_chunk,
        },
        SamplingError::Cancelled => SamplingError::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_sampling_types::ApiErrorCode;
    use reqwest::StatusCode;

    fn api_err(status: StatusCode, message: &str) -> SamplingError {
        SamplingError::Api {
            status,
            message: message.to_string(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        }
    }

    fn api_err_with_retry_after(status: StatusCode, retry_after: u64) -> SamplingError {
        SamplingError::Api {
            status,
            message: "x".to_string(),
            model_metadata: None,
            retry_after_secs: Some(retry_after),
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        }
    }

    #[test]
    fn limit_at_give_up_uses_only_the_actual_reset() {
        use fuigo_sampling_types::limit::LimitKind;
        let mut err = api_err(StatusCode::TOO_MANY_REQUESTS, "busy");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-ratelimit-reset-tokens", "8s".parse().unwrap());
        if let SamplingError::Api {
            retry_after_secs, ..
        } = &mut err
        {
            *retry_after_secs =
                crate::client::extract_retry_after(StatusCode::TOO_MANY_REQUESTS, &headers);
            assert_eq!(*retry_after_secs, Some(8));
        }
        let RetryDecision::Fatal(err) = classify_error(&err, 1, 15, 2) else {
            panic!()
        };
        let mut info = crate::SamplingErrorInfo::from(&err);
        let hit = |info: &crate::SamplingErrorInfo| limit_hit(info, "p", "m").unwrap();
        assert_eq!(hit(&info).kind, LimitKind::Rate);
        assert!(hit(&info).reset_at.is_none());
        headers.insert("retry-after", "300".parse().unwrap());
        info.upstream_details = crate::client::upstream_headers(&headers);
        let now = chrono::Utc::now();
        assert!((hit(&info).reset_at.unwrap() - now).num_seconds() >= 300);
        headers.insert("retry-after", "86400".parse().unwrap());
        info.upstream_details = crate::client::upstream_headers(&headers).with_body(429, b"{}");
        assert!((hit(&info).reset_at.unwrap() - now).num_seconds() >= 86400);
        info.upstream_details.flux_routed = true;
        info.upstream_details = info.upstream_details.with_body(
            429,
            br#"{"error":{"code":"hourly_burn_limit","resets_at":"2035-01-01T04:05:00Z"}}"#,
        );
        assert_eq!(hit(&info).kind, LimitKind::Usage);
        assert_eq!(
            hit(&info).reset_at.unwrap().to_rfc3339(),
            "2035-01-01T04:05:00+00:00"
        );
        info.upstream_details = info
            .upstream_details
            .with_body(403, br#"{"error":{"code":"key_revoked"}}"#);
        assert!(limit_hit(&info, "p", "m").is_none());
    }

    #[test]
    fn the_resend_window_holds_a_stalled_provider_s_resend() {
        assert!(window_applies(&SamplingError::IdleTimeout {
            elapsed_secs: 600
        }));
    }

    #[test]
    fn resolve_max_retries_env_override_takes_precedence() {
        assert_eq!(resolve_max_retries_with_env(Some("9"), Some(3)), 9);
    }

    #[test]
    fn resolve_max_retries_falls_back_to_model() {
        assert_eq!(resolve_max_retries_with_env(None, Some(7)), 7);
    }

    #[test]
    fn resolve_max_retries_default() {
        assert_eq!(
            resolve_max_retries_with_env(None, None),
            DEFAULT_MAX_RETRIES
        );
    }

    #[test]
    fn resolve_max_retries_invalid_env_falls_through() {
        assert_eq!(resolve_max_retries_with_env(Some("abc"), Some(4)), 4);
    }

    #[test]
    fn backoff_first_retry_is_around_two_seconds() {
        let backoff = retry_backoff_with_jitter(1);
        assert!(
            backoff >= Duration::from_millis(1600) && backoff <= Duration::from_millis(2400),
            "first retry backoff out of range: {:?}",
            backoff
        );
    }

    #[test]
    fn backoff_doubles_then_caps_at_thirty_seconds() {
        let r2 = retry_backoff_with_jitter(2);
        assert!(r2 >= Duration::from_millis(3200) && r2 <= Duration::from_millis(4800));

        let r10 = retry_backoff_with_jitter(10);
        assert!(r10 >= Duration::from_millis(24_000) && r10 <= Duration::from_millis(36_000));
    }

    #[test]
    fn backoff_zero_retry_count_is_well_defined() {
        let backoff = retry_backoff_with_jitter(0);
        assert!(backoff >= Duration::from_millis(1600) && backoff <= Duration::from_millis(2400));
    }

    #[test]
    fn classify_auth_error_emits_to_session() {
        let err = SamplingError::auth_unknown("bad token");
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::EmitToSession(SamplingError::Auth { .. }) => {}
            other => panic!("expected EmitToSession(Auth), got {other:?}"),
        }
    }

    #[test]
    fn classify_unauthorized_emits_to_session() {
        let err = api_err(StatusCode::UNAUTHORIZED, "no");
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::EmitToSession(SamplingError::Api { status, .. }) => {
                assert_eq!(status, StatusCode::UNAUTHORIZED);
            }
            other => panic!("expected EmitToSession(Api 401), got {other:?}"),
        }
    }

    #[test]
    fn classify_encrypted_content_emits_to_session() {
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "Could not decrypt the provided encrypted_content",
        );
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::EmitToSession(_) => {}
            other => panic!("expected EmitToSession, got {other:?}"),
        }
    }

    #[test]
    fn classify_payload_too_large_strips_images() {
        let err = api_err(StatusCode::PAYLOAD_TOO_LARGE, "too big");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_processing_error_400_strips_images() {
        let err = api_err(StatusCode::BAD_REQUEST, "Could not process image");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_many_image_dimension_400_strips_images() {
        let err = api_err(
            StatusCode::BAD_REQUEST,
            "invalid_request_error: messages.0.content.4.image.source.base64.data: \
             At least one of the image dimensions exceed max allowed size for \
             many-image requests: 2000 pixels",
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_processing_error_500_wrapped_strips_images() {
        let err = api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "upstream: 400 Bad Request: Could not process image",
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_processing_error_takes_priority_over_5xx_retry() {
        let err = api_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not process image: bad format",
        );
        assert!(
            err.is_retryable(),
            "500 is retryable without the image-processing guard"
        );
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_400_strips_even_with_should_retry_false() {
        let err = SamplingError::Api {
            status: StatusCode::BAD_REQUEST,
            message: "some future wording without the legacy phrase".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: Some(ApiErrorCode::InvalidImage),
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_image_stream_error_strips_instead_of_blind_retry() {
        let err = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "invalid_request_error".into(),
            message: "Base64 string of provided image cannot be decoded.".into(),
            code: Some(ApiErrorCode::InvalidImage),
        };
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));

        let unrelated = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "overloaded_error".into(),
            message: "The server is overloaded.".into(),
            code: None,
        };
        assert!(!matches!(
            classify_error(&unrelated, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithImageStrip
        ));
    }

    #[test]
    fn classify_rate_limited_uses_retry_after() {
        let err = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 7);
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff {
                backoff,
                is_rate_limited,
            } => {
                assert!(is_rate_limited);
                assert_eq!(backoff, Duration::from_secs(7));
            }
            other => panic!("expected RetryWithBackoff, got {other:?}"),
        }
    }

    #[test]
    fn tpm_429_with_retry_after_backs_off_despite_size_text() {
        // A TPM 429 often carries size wording ("Request too large for model...") plus a Retry-After promising capacity later
        // The size veto must not fast-fail it
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "Request too large for model: Limit 30000, Requested 50000 tokens per min"
                .to_string(),
            model_metadata: None,
            retry_after_secs: Some(7),
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff {
                is_rate_limited, ..
            } => assert!(is_rate_limited),
            other => panic!("expected RetryWithBackoff, got {other:?}"),
        }
        // Without Retry-After the same message fast-fails: the request exceeds the per-minute cap outright and retrying is futile
        let no_retry_after = api_err(
            StatusCode::TOO_MANY_REQUESTS,
            "Request too large for model: Limit 30000, Requested 50000 tokens per min",
        );
        assert!(matches!(
            classify_error(&no_retry_after, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn a_zero_retry_after_does_not_become_a_zero_backoff() {
        // `Retry-After: 0` (and, before the header fallbacks learned to drop a
        // zero, an already-refilled token bucket) produced
        // `RetryWithBackoff { backoff: ZERO }`, which `request_task` turns into
        // an immediate re-dispatch -- a hot retry loop against a provider that
        // just rate-limited us, up to `rate_limit_threshold` times.
        let err = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 0);
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff {
                backoff,
                is_rate_limited,
            } => {
                assert!(is_rate_limited);
                assert!(
                    backoff > Duration::ZERO,
                    "a rate limit must never retry with no wait at all",
                );
            }
            other => panic!("expected RetryWithBackoff, got {other:?}"),
        }
        // A real server-stated wait is still honoured verbatim.
        let err = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 7);
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff { backoff, .. } => {
                assert_eq!(backoff, Duration::from_secs(7));
            }
            other => panic!("expected RetryWithBackoff, got {other:?}"),
        }
    }

    #[test]
    fn rate_limit_retry_layer_splits_by_threshold() {
        let err = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 5);
        assert!(
            matches!(
                classify_error(&err, 0, 15, RATE_LIMIT_RETRY_DISABLED),
                RetryDecision::Fatal(_)
            ),
            "disabled threshold must surface the first 429, not wait internally"
        );
        assert!(
            matches!(
                classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
                RetryDecision::RetryWithBackoff {
                    is_rate_limited: true,
                    ..
                }
            ),
            "default threshold keeps the sampler's own 429 retry"
        );
    }

    #[test]
    fn classify_rate_limited_capped_at_threshold() {
        let err = api_err(StatusCode::TOO_MANY_REQUESTS, "slow");
        match classify_error(&err, 1, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::Api { status, .. }) => {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
            }
            other => panic!("expected Fatal at threshold, got {other:?}"),
        }
    }

    #[test]
    fn zero_retry_budget_never_reuses_a_model_output_cap() {
        for err in [
            api_err(StatusCode::INTERNAL_SERVER_ERROR, "boom"),
            api_err(StatusCode::PAYLOAD_TOO_LARGE, "too big"),
            api_err(StatusCode::BAD_REQUEST, "Could not process image"),
            SamplingError::EmptyResponse {
                context: fuigo_sampling_types::EmptyResponseContext {
                    reason: fuigo_sampling_types::EmptyReason::NoVisibleContent,
                    had_reasoning: false,
                    content_len: 0,
                    tool_call_count: 0,
                    finish_reason: Some("stop".into()),
                    completion_tokens: Some(1),
                    reasoning_tokens: Some(0),
                    prompt_tokens: Some(10),
                    model: "m".into(),
                    first_choice_seen: true,
                    attempts: None,
                },
            },
        ] {
            assert!(matches!(
                classify_error(&err, 0, 0, RATE_LIMIT_RETRY_THRESHOLD),
                RetryDecision::Fatal(_)
            ));
        }
    }

    #[test]
    fn classify_5xx_first_retry_rebuilds_client() {
        let err = api_err(StatusCode::INTERNAL_SERVER_ERROR, "boom");
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { backoff } => {
                assert!(backoff >= Duration::from_millis(1600));
            }
            other => panic!("expected RetryWithClientRebuild, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn transport_failure_first_retry_skips_the_server_backoff() {
        const CONNECT_GUARD: Duration = Duration::from_secs(5);

        // A held closed port, not `127.0.0.1:0`: WSL2 mirrored networking never refuses a connect to a closed
        // IPv4 loopback port, so that connect hangs past the guard instead of failing.
        let refused = fuigo_test_support::refused_loopback_url();
        let send_err = tokio::time::timeout(CONNECT_GUARD, reqwest::get(&refused))
            .await
            .expect("a refused connect fails well within the guard")
            .expect_err("connecting to a closed port must fail");
        let err = SamplingError::Http(send_err);

        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { backoff } => assert!(
                backoff >= Duration::from_millis(160) && backoff <= Duration::from_millis(240),
                "transport rebuild must not wait the 2s server backoff: {backoff:?}"
            ),
            other => panic!("expected RetryWithClientRebuild, got {other:?}"),
        }

        match classify_error(&err, 1, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { backoff } => {
                assert!(backoff >= Duration::from_millis(3200), "{backoff:?}");
            }
            other => panic!("expected Retry, got {other:?}"),
        }
    }

    #[test]
    fn classify_cloudflare_522_is_retryable() {
        let err = api_err(
            StatusCode::from_u16(522).unwrap(),
            "Connection to Fuigo timed out or was interrupted. (HTTP 522).",
        );
        match classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { .. } => {}
            other => panic!("expected RetryWithClientRebuild for 522, got {other:?}"),
        }
        match classify_error(&err, 1, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { .. } => {}
            other => panic!("expected Retry for 522 attempt 2, got {other:?}"),
        }
    }

    #[test]
    fn classify_cloudflare_525_is_fatal_even_with_should_retry_true() {
        for should_retry in [None, Some(true)] {
            let err = SamplingError::Api {
                status: StatusCode::from_u16(525).unwrap(),
                message: "Secure connection to Fuigo failed. (HTTP 525).".into(),
                model_metadata: None,
                retry_after_secs: None,
                should_retry,
                error_code: None,
                upstream_state: None,
                upstream_type: None,
                upstream_details: Default::default(),
            };
            match classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
                RetryDecision::Fatal(SamplingError::Api { status, .. }) => {
                    assert_eq!(status.as_u16(), 525);
                }
                other => panic!("expected Fatal for 525 ({should_retry:?}), got {other:?}"),
            }
        }
    }

    #[test]
    fn classify_clamps_and_jitters_retry_after_on_generic_path_but_not_on_429() {
        let edge = api_err_with_retry_after(StatusCode::from_u16(522).unwrap(), 120);
        match classify_error(&edge, 1, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { backoff } => {
                assert!(backoff >= Duration::from_secs(24), "got {backoff:?}");
                assert!(backoff <= Duration::from_secs(36), "got {backoff:?}");
            }
            other => panic!("expected Retry for 522, got {other:?}"),
        }

        let rate_limited = api_err_with_retry_after(StatusCode::TOO_MANY_REQUESTS, 120);
        match classify_error(&rate_limited, 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithBackoff { backoff, .. } => {
                assert_eq!(backoff, Duration::from_secs(120));
            }
            other => panic!("expected RetryWithBackoff for 429, got {other:?}"),
        }
    }

    #[test]
    fn classify_5xx_subsequent_retry_uses_plain_retry() {
        let err = api_err(StatusCode::BAD_GATEWAY, "boom");
        match classify_error(&err, 1, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Retry { backoff } => {
                assert!(backoff >= Duration::from_millis(3200));
            }
            other => panic!("expected Retry, got {other:?}"),
        }
    }

    #[test]
    fn classify_5xx_exhausted_retries_is_fatal() {
        let err = api_err(StatusCode::SERVICE_UNAVAILABLE, "boom");
        match classify_error(&err, 4, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::Api { .. }) => {}
            other => panic!("expected Fatal, got {other:?}"),
        }
    }

    #[test]
    fn classify_event_stream_error_is_retryable() {
        let err = SamplingError::EventStreamError("connection reset".into());
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { .. } => {}
            other => panic!("expected RetryWithClientRebuild, got {other:?}"),
        }
    }

    #[test]
    fn classify_stream_error_is_retryable() {
        let err = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "transient".into(),
            message: "x".into(),
            code: None,
        };
        match classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { .. } => {}
            other => panic!("expected RetryWithClientRebuild for StreamError, got {other:?}"),
        }
    }

    /// 50.7: a model call that stalls is resent once, on a fresh connection, before the turn is failed.
    /// The resend is capped at one (a stall costs minutes of waiting each), whatever `max_retries` allows.
    #[test]
    fn classify_idle_timeout_retries_once_then_fails() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 300 };
        match classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::RetryWithClientRebuild { .. } => {}
            other => {
                panic!("expected the first stall to be resent on a rebuilt client, got {other:?}")
            }
        }
        match classify_error(&err, 1, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::IdleTimeout { elapsed_secs: 300 }) => {}
            other => panic!("expected Fatal(IdleTimeout) after the one resend, got {other:?}"),
        }
    }

    #[test]
    fn idle_timeout_retry_never_outruns_a_lowered_budget() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 300 };
        assert!(matches!(
            classify_error(&err, 0, 1, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(SamplingError::IdleTimeout { .. })
        ));
        assert!(matches!(
            classify_error(&err, 0, 0, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(SamplingError::IdleTimeout { .. })
        ));
        assert_eq!(effective_max_retries(&err, 15), 2);
    }

    #[test]
    fn classify_invalid_config_is_fatal() {
        let err = SamplingError::InvalidConfiguration("missing model");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(SamplingError::InvalidConfiguration(_))
        ));
    }

    #[test]
    fn classify_api_400_non_encrypted_is_fatal() {
        let err = api_err(StatusCode::BAD_REQUEST, "Invalid model parameter");
        assert!(matches!(
            classify_error(&err, 0, 5, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    fn serialization_err() -> SamplingError {
        SamplingError::Serialization(serde_json::from_str::<i32>("not a number").unwrap_err())
    }

    #[test]
    fn clone_error_preserves_serialization_and_non_retryability() {
        let cloned = clone_error(&serialization_err());
        assert!(
            matches!(cloned, SamplingError::Serialization(_)),
            "expected Serialization, got {cloned:?}"
        );
        assert!(!cloned.is_retryable());
        assert!(
            cloned.to_string().contains("line 1 column"),
            "original position text must survive the clone: {cloned}"
        );
    }

    #[test]
    fn clone_error_preserves_stream_error_code() {
        let cloned = clone_error(&SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "invalid_request_error".into(),
            message: "bad image".into(),
            code: Some(ApiErrorCode::InvalidImage),
        });
        let SamplingError::StreamError { code, .. } = &cloned else {
            panic!("expected StreamError, got {cloned:?}");
        };
        assert_eq!(*code, Some(ApiErrorCode::InvalidImage));
        assert!(cloned.is_image_processing_error());
    }

    #[test]
    fn classify_serialization_is_fatal_on_first_attempt() {
        match classify_error(&serialization_err(), 0, 15, RATE_LIMIT_RETRY_THRESHOLD) {
            RetryDecision::Fatal(SamplingError::Serialization(_)) => {}
            other => panic!("expected Fatal(Serialization) on attempt 1, got {other:?}"),
        }
    }

    #[test]
    fn format_includes_retry_prefix_when_count_present() {
        let err = SamplingError::auth_unknown("bad");
        let s = format_sampling_error(&err, Some(3));
        assert!(s.starts_with("Request failed after 3 retries."));
    }

    #[test]
    fn format_omits_retry_prefix_when_count_absent() {
        let err = SamplingError::auth_unknown("bad");
        let s = format_sampling_error(&err, None);
        assert!(!s.starts_with("Request failed after"));
        assert!(s.starts_with("Authentication failed:"));
    }

    #[test]
    fn format_includes_status_hint_for_known_codes() {
        let err = api_err(StatusCode::PAYLOAD_TOO_LARGE, "big");
        let s = format_sampling_error(&err, None);
        assert!(s.contains("HTTP 413"));
        assert!(s.contains("request too large"));
    }

    #[test]
    fn format_idle_timeout_includes_elapsed_secs() {
        let err = SamplingError::IdleTimeout { elapsed_secs: 240 };
        let s = format_sampling_error(&err, None);
        assert!(s.contains("240s"));
    }

    #[test]
    fn should_retry_false_overrides_retryable_status() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn context_length_overflow_is_fatal_even_as_500() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "none: The prompt is too long for this model's context window.".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn drifted_size_overflow_wordings_are_fatal_on_turn_path() {
        // Size-worded errors with no code must fail fast, not burn the retry budget
        let api_500 = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "exceed_context_size_error: request (300000 tokens) exceeds the model \
                      context size"
                .into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(matches!(
            classify_error(&api_500, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));

        let stream = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "BAD_REQUEST".into(),
            message: "Input length (300000 tokens) exceeds the maximum allowed length \
                      (200000 tokens)"
                .into(),
            code: None,
        };
        assert!(matches!(
            classify_error(&stream, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));

        // Token-tier code with an opaque message: fatal, no strip.
        let coded = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "BAD_REQUEST".into(),
            message: "request rejected".into(),
            code: Some(fuigo_sampling_types::ApiErrorCode::parse(
                "exceed_context_size_error",
            )),
        };
        assert!(matches!(
            classify_error(&coded, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    #[test]
    fn byte_size_coded_errors_get_image_strip_before_the_veto() {
        // Byte-size codes get the 413 remedy: strip images and retry once; the caller upgrades to Fatal when nothing is left to strip
        for code in ["413", "payload_too_large", "request_too_large"] {
            let coded = SamplingError::StreamError {
                upstream: Default::default(),
                error_type: "BAD_REQUEST".into(),
                message: "request rejected".into(),
                code: Some(fuigo_sampling_types::ApiErrorCode::parse(code)),
            };
            assert!(
                matches!(
                    classify_error(&coded, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
                    RetryDecision::RetryWithImageStrip
                ),
                "expected image strip for coded {code}"
            );
        }
    }

    #[test]
    fn should_retry_true_falls_through_to_existing_logic() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: Some(true),
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithClientRebuild { .. }
        ));
    }

    #[test]
    fn should_retry_absent_falls_through() {
        let err = SamplingError::Api {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: "boom".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::RetryWithClientRebuild { .. }
        ));
    }

    #[test]
    fn classify_doom_loop_detected_is_retry_with_immediate_backoff() {
        let err = SamplingError::DoomLoopDetected {
            triggers: vec!["tail_repetition:8@thinking".into()],
            aborted_at_chunk: None,
        };
        for retry_count in [0, 5, 99] {
            match classify_error(&err, retry_count, 2, RATE_LIMIT_RETRY_THRESHOLD) {
                RetryDecision::Retry { backoff } => {
                    assert!(backoff <= Duration::from_millis(250), "near-immediate");
                }
                other => panic!("expected Retry, got {other:?}"),
            }
        }
    }

    #[test]
    fn should_retry_false_on_429_is_fatal() {
        let err = SamplingError::Api {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: "rate limited".into(),
            model_metadata: None,
            retry_after_secs: Some(10),
            should_retry: Some(false),
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(matches!(
            classify_error(&err, 0, 15, RATE_LIMIT_RETRY_THRESHOLD),
            RetryDecision::Fatal(_)
        ));
    }

    fn empty_response(reason: fuigo_sampling_types::EmptyReason) -> SamplingError {
        let had_reasoning = reason == fuigo_sampling_types::EmptyReason::ReasoningOnly;
        SamplingError::EmptyResponse {
            context: fuigo_sampling_types::EmptyResponseContext {
                reason,
                had_reasoning,
                content_len: 0,
                tool_call_count: 0,
                finish_reason: Some("end_turn".into()),
                completion_tokens: Some(40),
                reasoning_tokens: Some(if had_reasoning { 39 } else { 0 }),
                prompt_tokens: Some(5000),
                model: "m".into(),
                first_choice_seen: true,
                attempts: None,
            },
        }
    }

    /// Drive `classify_error` the way `apply_retry_decision` does: each retrying decision bumps the count and sleeps its backoff, until a terminal decision.
    /// Returns the backoff slept before each resend.
    fn retry_ladder(err: &SamplingError, max_retries: u32) -> Vec<Duration> {
        let mut backoffs = Vec::new();
        let mut retry_count = 0;
        loop {
            match classify_error(err, retry_count, max_retries, RATE_LIMIT_RETRY_THRESHOLD) {
                RetryDecision::Retry { backoff }
                | RetryDecision::RetryWithBackoff { backoff, .. }
                | RetryDecision::RetryWithClientRebuild { backoff } => {
                    retry_count += 1;
                    backoffs.push(backoff);
                }
                RetryDecision::Fatal(_) => return backoffs,
                other => panic!("unexpected decision after {retry_count} retries: {other:?}"),
            }
            assert!(retry_count <= 1000, "retry ladder never terminated");
        }
    }

    /// The field "-32603 after five minutes": a reasoning-only reply was resent 14 more times over ~5 min on the default budget.
    /// Every empty reply, reasoning-only or fully empty, shares one budget of at most two resends 2 s apart.
    #[test]
    fn every_empty_response_shape_is_resent_at_most_twice_after_two_seconds() {
        use fuigo_sampling_types::EmptyReason::{NoVisibleContent, ReasoningOnly};
        for reason in [ReasoningOnly, NoVisibleContent] {
            let backoffs = retry_ladder(&empty_response(reason), DEFAULT_MAX_RETRIES);
            assert_eq!(
                backoffs,
                vec![Duration::from_secs(2); 2],
                "{reason}: two resends 2 s apart; got {} resends sleeping {:?} in total",
                backoffs.len(),
                backoffs.iter().sum::<Duration>()
            );
        }
    }

    /// The empty-response cap is a ceiling: a lower configured budget still wins, a higher one never raises it.
    #[test]
    fn empty_response_cap_is_a_ceiling_on_the_configured_budget() {
        use fuigo_sampling_types::EmptyReason::{NoVisibleContent, ReasoningOnly};
        for reason in [ReasoningOnly, NoVisibleContent] {
            let err = empty_response(reason);
            assert!(
                retry_ladder(&err, 1).is_empty(),
                "{reason}: budget 1 never resends"
            );
            assert_eq!(retry_ladder(&err, 2).len(), 1, "{reason}: budget 2");
            assert_eq!(retry_ladder(&err, 100).len(), 2, "{reason}: the cap wins");
        }
    }

    /// The announced denominator never promises a resend the shared configured budget cannot fund.
    #[test]
    fn the_announced_empty_response_cap_never_promises_unfundable_resends() {
        // The default budget funds every resend the cap allows.
        assert_eq!(
            empty_response_announced_attempts(
                EMPTY_RESPONSE_MAX_ATTEMPTS,
                1,
                1,
                DEFAULT_MAX_RETRIES
            ),
            3
        );
        assert_eq!(
            empty_response_announced_attempts(
                EMPTY_RESPONSE_MAX_ATTEMPTS,
                2,
                2,
                DEFAULT_MAX_RETRIES
            ),
            3
        );
        // An earlier retry of another kind spends the same budget: after a 503 resend the
        // cap is still fundable on the default budget, but not on a lowered one.
        assert_eq!(
            empty_response_announced_attempts(
                EMPTY_RESPONSE_MAX_ATTEMPTS,
                1,
                2,
                DEFAULT_MAX_RETRIES
            ),
            3
        );
        assert_eq!(
            empty_response_announced_attempts(EMPTY_RESPONSE_MAX_ATTEMPTS, 1, 2, 3),
            2,
            "one 503 resend then one empty resend spends a budget of 3: no second empty resend"
        );
        assert_eq!(
            empty_response_announced_attempts(EMPTY_RESPONSE_MAX_ATTEMPTS, 1, 1, 2),
            2,
            "FUIGO_MAX_RETRIES=2 funds exactly this resend"
        );
    }

    /// Every other retryable kind keeps the configured budget and the 2 s doubling ladder capped at 30 s.
    #[test]
    fn other_retryable_errors_keep_the_configured_budget_and_ladder() {
        for err in [
            api_err(StatusCode::SERVICE_UNAVAILABLE, "overloaded"),
            SamplingError::EventStreamError("connection reset".into()),
        ] {
            let backoffs = retry_ladder(&err, DEFAULT_MAX_RETRIES);
            assert_eq!(backoffs.len(), DEFAULT_MAX_RETRIES as usize - 1, "{err}");
            assert!(
                backoffs[5] >= Duration::from_secs(24) && backoffs[5] <= Duration::from_secs(36),
                "{err}: sixth resend waits the capped 30 s (+/-20%): {:?}",
                backoffs[5]
            );
        }
    }

    /// Only a think-only reply on Chat Completions gets the larger budget; every other backend and reason keeps the shared cap.
    #[test]
    fn the_think_only_budget_is_chat_completions_only() {
        use fuigo_sampling_types::EmptyReason::{NoVisibleContent, ReasoningOnly};
        assert_eq!(
            empty_response_max_attempts(ReasoningOnly, &ApiBackend::ChatCompletions),
            THINK_ONLY_MAX_ATTEMPTS
        );
        for backend in [ApiBackend::Responses, ApiBackend::Messages] {
            assert_eq!(
                empty_response_max_attempts(ReasoningOnly, &backend),
                EMPTY_RESPONSE_MAX_ATTEMPTS
            );
        }
        for backend in [
            ApiBackend::ChatCompletions,
            ApiBackend::Responses,
            ApiBackend::Messages,
        ] {
            assert_eq!(
                empty_response_max_attempts(NoVisibleContent, &backend),
                EMPTY_RESPONSE_MAX_ATTEMPTS
            );
        }
        // `classify_error` itself is unchanged: it still holds every empty reply to the shared cap.
        assert_eq!(
            effective_max_retries(&empty_response(ReasoningOnly), DEFAULT_MAX_RETRIES),
            EMPTY_RESPONSE_MAX_ATTEMPTS
        );
    }
}
