//! The actor's `Submit` handler spawns this task; it owns the retry loop and consumes a Layer 2 stream from the matching backend transform.
//! Cancellation is cooperative via `CancellationToken`.

use std::pin::pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use fuigo_sampling_types::{
    AttemptAccounting, ConversationRequest, ConversationResponse, EmptyResponseContext,
    OutputRetries, SamplingError, SentCredential, TokenUsage, error::Result as SamplingResult,
};

use crate::actor::request_metadata::{
    CompletionState, SamplingResultWithMetrics, merge_signal_labels,
};
use crate::client::{ApiBackend, SamplingClient};
use crate::config::{RetryPolicy, SamplerConfig};
use crate::doom_loop_recovery::{FailedResponseCapture, append_recovery_context};
use crate::events::{
    SamplingChannel, SamplingErrorInfo, SamplingErrorKind, SamplingEvent, StripReason,
};
use crate::handle::CollectedSamplingResult;
use crate::metrics::InferenceLatencyStats;
use crate::retry::{
    self as retry_mod, RetryDecision, StepSends, classify_error, clone_error, resolve_max_retries,
};
use crate::stream::responses::stream_responses_tracked;
use crate::stream::stream_messages;
use crate::types::RequestId;

/// Default per-chunk idle timeout when neither config nor caller supplies one.
/// Matches the shell's session-level default of 5 minutes.
/// That is long enough for cold-start reasoning and short enough to detect dead streams before the user gives up.
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;

/// Carried by every think-only resend, numbered so no resend repeats an earlier request.
/// An unchanged resend to a deterministic model (temperature 0, fixed seed) replays the same think-only reply.
const THINK_ONLY_NUDGE: &str = "Your last reply ended after reasoning, with no answer and no tool call. Reply to the user now with a visible answer, or make the tool call you planned.";

/// Replace any earlier think-only nudge with one numbered for this resend, so the request carries exactly one nudge.
fn set_think_only_nudge(items: &mut Vec<fuigo_sampling_types::ConversationItem>, resend: usize) {
    use fuigo_sampling_types::conversation::{ContentPart, ConversationItem, SyntheticReason};
    items.retain(|item| {
        !matches!(item, ConversationItem::User(u)
            if u.synthetic_reason == Some(SyntheticReason::SystemReminder)
                && matches!(u.content.first(), Some(ContentPart::Text { text }) if text.starts_with(THINK_ONLY_NUDGE)))
    });
    items.push(ConversationItem::system_reminder(format!(
        "{THINK_ONLY_NUDGE} (resend {resend})"
    )));
}

/// Provider reports are cumulative within an attempt, additive between attempts.
#[derive(Debug, Default)]
pub struct AccountingLedger {
    prior: AttemptAccounting,
    current: AttemptAccounting,
}

impl AccountingLedger {
    fn begin_attempt(&mut self) {
        self.prior = self.snapshot();
        // No liability until the request is sent (`AccountingEvents::set_liability`).
        self.current = AttemptAccounting::default();
    }

    fn observe(&mut self, report: &AttemptAccounting) {
        if let Some(usage) = &report.usage {
            self.current.usage = Some(usage.clone());
        }
        if report.cost_usd_ticks.is_some() {
            self.current.cost_usd_ticks = report.cost_usd_ticks;
        }
        // Only a provider terminal with usage can resolve this attempt's liability.
        self.current.unknown_liability |= report.unknown_liability;
    }

    fn terminal(&mut self, response: &ConversationResponse) {
        // A later accounting frame may have arrived while draining after completion.
        if !crate::request_accounting::observed_wire_accounting() {
            self.observe(&AttemptAccounting {
                usage: response.usage.clone(),
                cost_usd_ticks: response.cost_usd_ticks,
                ..Default::default()
            });
        }
        self.current.unknown_liability = response.usage.is_none();
        // A finished answer without usage has a price nobody reported. A cut attempt is counted as cut instead.
        self.current.cost_missing_calls = u64::from(response.usage.is_none());
    }

    pub fn snapshot(&self) -> AttemptAccounting {
        let mut total = self.prior.clone();
        merge_attempt_usage(&mut total.usage, self.current.usage.clone());
        total.cost_usd_ticks = sum_cost_ticks(total.cost_usd_ticks, self.current.cost_usd_ticks);
        if self.current.cost_usd_ticks.is_none() {
            total.cost_missing_calls += if self.current.usage.is_some() {
                1
            } else {
                self.current.cost_missing_calls
            };
        }
        total.unknown_liability |= self.current.unknown_liability;
        total
    }
}

#[derive(Clone)]
struct AccountingEvents {
    tx: mpsc::UnboundedSender<SamplingEvent>,
    ledger: Arc<Mutex<AccountingLedger>>,
}

impl AccountingEvents {
    fn new(tx: mpsc::UnboundedSender<SamplingEvent>) -> Self {
        Self {
            tx,
            ledger: Arc::default(),
        }
    }

    fn snapshot(&self) -> AttemptAccounting {
        self.ledger.lock().expect("accounting ledger").snapshot()
    }

    /// Whether the attempt in flight may be charged. Sent on at once: a cancel can end the request at any moment.
    fn set_liability(&self, request_id: &RequestId, unknown_liability: bool) {
        let accounting = {
            let mut ledger = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
            ledger.current.unknown_liability = unknown_liability;
            ledger.snapshot()
        };
        let _ = self.tx.send(SamplingEvent::AttemptAccounting {
            request_id: request_id.clone(),
            accounting,
        });
    }

    // Same signature as `mpsc::UnboundedSender::send`, which callers already match on.
    #[allow(clippy::result_large_err)]
    fn send(&self, event: SamplingEvent) -> Result<(), mpsc::error::SendError<SamplingEvent>> {
        match event {
            SamplingEvent::AttemptAccounting {
                request_id,
                accounting,
            } => {
                let accounting = {
                    let mut ledger = self.ledger.lock().expect("accounting ledger");
                    ledger.observe(&accounting);
                    ledger.snapshot()
                };
                self.tx.send(SamplingEvent::AttemptAccounting {
                    request_id,
                    accounting,
                })
            }
            SamplingEvent::Failed { ref request_id, .. }
            | SamplingEvent::Completed { ref request_id, .. } => {
                self.tx.send(SamplingEvent::AttemptAccounting {
                    request_id: request_id.clone(),
                    accounting: self.snapshot(),
                })?;
                self.tx.send(event)
            }
            other => self.tx.send(other),
        }
    }
}

/// Public result returned by `SamplerHandle::submit_and_collect`.
pub type CompletionResult = Result<(ConversationResponse, InferenceLatencyStats), SamplingError>;

#[derive(Debug)]
enum AttemptOutcome {
    /// Stream emitted [`SamplingEvent::Completed`] with a non-empty response.
    Completed {
        response: Box<ConversationResponse>,
        metrics: InferenceLatencyStats,
    },
    /// Stream emitted [`SamplingEvent::Completed`] but the response was empty (no text, no tool calls).
    /// The retry loop treats this as a transient failure (the model returned reasoning-only or the stream was truncated).
    /// Metrics from the empty attempt are discarded; a successful retry produces fresh ones.
    Empty {
        context: EmptyResponseContext,
        doom_loop_signals: Vec<String>,
        /// The attempt streamed visible text or a tool-call fragment before it ended empty.
        streamed_output: bool,
        /// Hash of the reply's reasoning text (`None` without any), to spot a model replaying the same think-only reply.
        reasoning_hash: Option<u64>,
    },
    /// Stream emitted [`SamplingEvent::Failed`].
    /// The captured raw error is what the retry loop classifies.
    /// If no rich error was captured (e.g. the failure was synthesised inside the L2 transform), `error` was rebuilt from the [`SamplingErrorInfo`].
    Failed {
        error: SamplingError,
        doom_loop_signals: Vec<String>,
        recovery_items: Vec<fuigo_sampling_types::ConversationItem>,
    },
    /// `cancel_token` fired mid-attempt.
    /// The retry loop bails out without further attempts.
    Cancelled,
    /// Failed to construct the underlying raw stream (e.g., HTTP connect error before any chunks arrive).
    InitFailed { error: SamplingError },
}

/// Run a single sampling request to completion (or final failure).
///
/// Returns the request id so the actor can clean it up from `active_requests` via [`tokio::task::JoinSet::join_next`].
pub(crate) async fn run_request_task(
    request_id: RequestId,
    request: ConversationRequest,
    config: SamplerConfig,
    retry_policy: RetryPolicy,
    event_tx: mpsc::UnboundedSender<SamplingEvent>,
    cancel_token: CancellationToken,
    completion: Option<oneshot::Sender<CollectedSamplingResult>>,
    accounting: Option<Arc<Mutex<AccountingLedger>>>,
) -> RequestId {
    let mut event_tx = AccountingEvents::new(event_tx);
    if let Some(accounting) = accounting {
        event_tx.ledger = accounting;
    }
    let mut completion = CompletionState::new(completion);
    completion.accounting = Arc::clone(&event_tx.ledger);
    let idle_timeout = Duration::from_secs(
        config
            .idle_timeout_secs
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS),
    );
    let configured_max_retries = config.max_retries.or(Some(retry_policy.max_retries));
    let max_retries = if configured_max_retries == Some(0) {
        0
    } else {
        resolve_max_retries(configured_max_retries)
    };

    // Build the initial client
    // Configuration errors here are fatal (no point retrying with the same broken config)
    let mut client = match SamplingClient::new(config.clone()) {
        Ok(c) => c,
        Err(err) => {
            let terminal_event_queued = emit_failed(&event_tx, &request_id, &err);
            send_completion(&mut completion, Err(err), terminal_event_queued);
            return request_id;
        }
    };

    let sampling_span = crate::sampling_log::request_span(
        &request_id,
        &config.model,
        &format!("{:?}", client.api_backend()),
        &fuigo_auth::redact_url(&config.base_url),
        &client.auth_info(),
    );
    if let Some(eff) = config.reasoning_effort {
        sampling_span.record("reasoning_effort", eff.as_str());
    }

    let mut request = request;
    request.restrict_screen(&config.base_url);
    // Earlier submissions of the same model call spent part of the one budget
    let mut retry_counts = RetryCounts {
        total: request.prior_sends,
        output: request.output_retries.take().unwrap_or_default(),
        first_send_at: Some(
            request
                .first_send_at
                .map_or_else(tokio::time::Instant::now, tokio::time::Instant::from_std),
        ),
        ..RetryCounts::default()
    };
    retry_counts.output.apply_image_repair(&mut request);
    // Doom-loop recovery keeps its own resample budget, independent of the transport/empty budget above
    let doom_policy = config.doom_loop_recovery;
    let doom_max_retries = doom_policy.map_or(0, |p| p.max_retries);
    let mut doom_retry_count: u32 = 0;
    let mut first_think_only_at: Option<tokio::time::Instant> = None;
    let mut think_only_nudged = false;
    let mut think_only_nudges = 0usize;
    let mut last_think_only_hash: Option<u64> = None;
    let output_observed = Arc::new(AtomicBool::new(false));

    loop {
        if cancel_token.is_cancelled() {
            retry_counts.output.stop();
            handle_cancellation(&event_tx, &request_id, &mut completion);
            return request_id;
        }

        // Once the resample budget is spent, the attempt runs with the abort disarmed so it can complete and be accepted as-is
        let doom_check = doom_policy.filter(|_| doom_retry_count < doom_max_retries);
        event_tx
            .ledger
            .lock()
            .expect("accounting ledger")
            .begin_attempt();
        let attempt_number = retry_counts.total + doom_retry_count + 1;
        completion.note_attempt(attempt_number);
        let receipt =
            crate::request_accounting::Attempt::new(&request, request_id.as_str(), attempt_number);
        let liability = (event_tx.clone(), request_id.clone());
        let usage = (event_tx.clone(), request_id.clone());
        let mut streamed = false;
        let (mut outcome, header_veto) = crate::client::with_retry_veto(
            receipt.scope(crate::request_accounting::watch_liability(
                move |unknown| liability.0.set_liability(&liability.1, unknown),
                client.scope_usage(
                    request.model.clone().unwrap_or_default(),
                    true,
                    move |_, tokens, cost_usd_ticks, _| {
                        let _ = usage.0.send(SamplingEvent::AttemptAccounting {
                            request_id: usage.1.clone(),
                            accounting: AttemptAccounting {
                                usage: tokens.cloned(),
                                cost_usd_ticks,
                                ..Default::default()
                            },
                        });
                    },
                    // Boxed: every wrapper and caller would otherwise carry the whole call by value on the session thread's stack.
                    Box::pin(
                        run_one_attempt(
                            &client,
                            request.clone(),
                            request_id.clone(),
                            idle_timeout,
                            &event_tx,
                            &cancel_token,
                            doom_check,
                            Arc::clone(&output_observed),
                            &mut streamed,
                        )
                        .instrument(sampling_span.clone()),
                    ),
                ),
            )),
        )
        .await;
        completion.provider_veto |= header_veto;
        if completion.provider_veto
            && !matches!(&outcome, AttemptOutcome::Failed { error, .. }
                | AttemptOutcome::InitFailed { error }
                if error.is_fixed_by_image_strip() || error.image_parameter().is_some())
        {
            retry_counts.output.stop();
        }

        let attempt_accounting = event_tx
            .ledger
            .lock()
            .expect("accounting ledger")
            .current
            .clone();
        let receipt_outcome = match &outcome {
            AttemptOutcome::Completed { .. } => crate::request_accounting::Outcome::Completed,
            AttemptOutcome::Cancelled => crate::request_accounting::Outcome::Cancelled,
            _ => crate::request_accounting::Outcome::Failed,
        };
        receipt.finish(
            receipt_outcome,
            attempt_accounting.usage,
            attempt_accounting.cost_usd_ticks,
        );
        if matches!(&outcome, AttemptOutcome::Completed { .. })
            && receipt.settle_execution().await.is_err()
        {
            outcome = AttemptOutcome::InitFailed {
                error: SamplingError::InvalidConfiguration(
                    "execution receipt settlement could not be persisted",
                ),
            };
        }

        let broken_output = match &outcome {
            AttemptOutcome::Empty {
                streamed_output, ..
            } => *streamed_output,
            AttemptOutcome::Failed { error, .. } | AttemptOutcome::InitFailed { error } => {
                streamed && !matches!(error, SamplingError::EmptyResponse { .. })
            }
            _ => false,
        };
        // Disabling sampler resends still leaves room for session resubmits.
        let send_room = if max_retries == 0 {
            u32::MAX
        } else {
            max_retries.saturating_sub(attempt_number)
        };
        retry_counts.output.record_attempt(broken_output, send_room);
        retry_counts.output_streamed |= streamed || retry_counts.output.remaining().is_some();
        // Ends only this request's own resends: the session may still ask again for the cut answer.
        retry_counts.blocked_by_output =
            retry_policy.retry_only_before_output && output_observed.load(Ordering::Relaxed);

        let error = match outcome {
            AttemptOutcome::Completed {
                mut response,
                mut metrics,
            } => {
                metrics.last_attempt_total_tokens = response
                    .usage
                    .as_ref()
                    .map(|usage| u64::from(usage.total_tokens));
                metrics.last_attempt_usage = response.usage.clone();
                let accounting = event_tx.snapshot();
                response.usage = accounting.usage;
                response.cost_usd_ticks = accounting.cost_usd_ticks;
                completion.merge_doom_loop_signals(
                    response
                        .doom_loop_signals
                        .iter()
                        .map(|signal| signal.raw.clone()),
                );
                metrics.attempts = retry_counts.total + doom_retry_count + 1;
                if let Some(policy) = doom_policy {
                    let confident = policy.confident_triggers(&response.doom_loop_signals);
                    if !confident.is_empty() {
                        tracing::warn!(
                            target: crate::sampling_log::TARGET,
                            triggers = ?confident,
                            attempt = doom_retry_count + 1,
                            outcome = "accepted_after_budget",
                            "doom-loop recovery: resample budget spent; accepting as-is"
                        );
                    }
                }
                // Record token usage on the sampling span alongside effort
                if let Some(usage) = response.usage.as_ref() {
                    sampling_span.record("output_tokens", usage.completion_tokens);
                    sampling_span.record("reasoning_tokens", usage.reasoning_tokens);
                }
                if !completion.image_probe.is_empty() {
                    let images = std::mem::take(&mut completion.image_probe);
                    emit_images_stripped(&event_tx, &request_id, images, StripReason::RefusedImage);
                }
                // Emit Completed only after the loop succeeds; the L2 stream's terminal event was suppressed by `run_one_attempt`
                let terminal_event_queued = event_tx
                    .send(SamplingEvent::Completed {
                        request_id: request_id.clone(),
                        response: response.clone(),
                        metrics: metrics.clone(),
                    })
                    .is_ok();
                send_completion(
                    &mut completion,
                    Ok((*response, metrics)),
                    terminal_event_queued,
                );
                return request_id;
            }
            AttemptOutcome::Empty {
                mut context,
                doom_loop_signals,
                streamed_output,
                reasoning_hash,
            } => {
                completion.merge_doom_loop_signals(doom_loop_signals);
                tracing::warn!(
                    target: crate::sampling_log::TARGET,
                    empty_response = true,
                    empty_reason = context.reason.as_str(),
                    had_reasoning = context.had_reasoning,
                    content_len = context.content_len,
                    tool_call_count = context.tool_call_count,
                    completion_tokens = context.completion_tokens.unwrap_or(0),
                    reasoning_tokens = context.reasoning_tokens.unwrap_or(0),
                    finish_reason = context.finish_reason_str(),
                    first_choice_seen = context.first_choice_seen,
                    model = %context.model,
                    "empty response from model: {reason}",
                    reason = context.reason,
                );
                // Once the unchanged resends are spent, a clean think-only reply gets one more resend that asks for the answer
                let think_only = context.reason == fuigo_sampling_types::EmptyReason::ReasoningOnly;
                let nudge_ready = !think_only_nudged
                    && think_only
                    && !streamed_output
                    && max_retries > 0
                    && retry_counts.can_resend();
                // The same think-only reply twice in a row: the model is stuck, so the plain resends left cannot help
                let stuck = think_only
                    && reasoning_hash.is_some()
                    && reasoning_hash == last_think_only_hash;
                if think_only {
                    last_think_only_hash = reasoning_hash;
                }
                let empty_cap =
                    retry_mod::empty_response_max_attempts(context.reason, &client.api_backend());
                let mut resends_spent = false;
                // A think-only reply on Chat Completions gets a larger budget of unchanged resends (`THINK_ONLY_MAX_ATTEMPTS`)
                // The extra ones are made only for a clean attempt and inside the window from the first think-only reply
                if empty_cap > retry_mod::EMPTY_RESPONSE_MAX_ATTEMPTS {
                    let first = *first_think_only_at.get_or_insert_with(tokio::time::Instant::now);
                    resends_spent = !think_only_resend_allowed(
                        retry_counts.empty_response,
                        streamed_output,
                        first.elapsed(),
                    );
                }
                // A think-only reply to the nudged resend ends the request: the nudge was its last attempt
                if resends_spent && !nudge_ready || think_only && think_only_nudged {
                    tracing::warn!(
                        target: crate::sampling_log::TARGET,
                        attempts = retry_counts.empty_response + 1,
                        streamed_output,
                        think_only_nudged,
                        "think-only: no further resend (nudged, output streamed or resend window spent)"
                    );
                    context.attempts = Some(retry_counts.empty_response + 1);
                    let err = SamplingError::EmptyResponse { context };
                    let terminal_event_queued = emit_failed_with_veto(
                        &event_tx,
                        &request_id,
                        &err,
                        completion.provider_veto,
                    );
                    send_completion(&mut completion, Err(err), terminal_event_queued);
                    hand_off_attempt(false, &receipt, &cancel_token).await;
                    return request_id;
                }
                let err = SamplingError::EmptyResponse { context };
                if nudge_ready
                    && (stuck
                        || resends_spent
                        || empty_resends_spent(&err, &retry_counts, max_retries, empty_cap))
                {
                    think_only_nudged = true;
                    think_only_nudges += 1;
                    set_think_only_nudge(&mut request.items, think_only_nudges);
                    let attempt = retry_counts.record_resend(true, false);
                    tracing::warn!(
                        target: crate::sampling_log::TARGET,
                        attempts = attempt,
                        "think-only: unchanged resends spent, one resend with a nudge to answer"
                    );
                    // Announced as the last of `attempt + 1` attempts (the original counts), like the budgeted resends' x/cap
                    emit_retrying(&event_tx, &request_id, attempt, attempt + 1, &err);
                    hand_off_attempt(true, &receipt, &cancel_token).await;
                    continue;
                }
                if think_only && !streamed_output {
                    think_only_nudges += 1;
                    set_think_only_nudge(&mut request.items, think_only_nudges);
                }
                err
            }
            AttemptOutcome::Failed {
                error,
                doom_loop_signals,
                recovery_items,
            } => {
                completion.merge_doom_loop_signals(doom_loop_signals);
                if let SamplingError::DoomLoopDetected {
                    triggers,
                    aborted_at_chunk,
                } = &error
                    && retry_counts.can_resend()
                {
                    let backoff = retry_mod::doom_loop_backoff(doom_retry_count + 1);
                    doom_retry_count += 1;
                    completion.record_recovery_attempt(triggers.clone(), *aborted_at_chunk);
                    append_recovery_context(&mut request, recovery_items);
                    tracing::warn!(
                        target: crate::sampling_log::TARGET,
                        reason = %error,
                        attempt = doom_retry_count,
                        max_retries = doom_max_retries,
                        outcome = "resampled_with_reminder",
                        "doom-loop recovery: retaining the failed response and retrying with guidance"
                    );
                    emit_retrying(
                        &event_tx,
                        &request_id,
                        doom_retry_count,
                        doom_max_retries,
                        &error,
                    );
                    if sleep_or_cancel(backoff, &cancel_token).await {
                        hand_off_attempt(true, &receipt, &cancel_token).await;
                        continue;
                    }
                    handle_cancellation(&event_tx, &request_id, &mut completion);
                    return request_id;
                }
                error
            }
            AttemptOutcome::Cancelled => {
                retry_counts.output.stop();
                handle_cancellation(&event_tx, &request_id, &mut completion);
                return request_id;
            }
            AttemptOutcome::InitFailed { error } => error,
        };
        let resent = apply_retry_decision(
            &error,
            &mut retry_counts,
            max_retries,
            &retry_policy,
            &event_tx,
            &request_id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
        )
        .await;
        if !hand_off_attempt(resent, &receipt, &cancel_token).await {
            return request_id;
        }
    }
}

/// Resends one request has made so far, per budget (doom-loop resamples keep their own count in the request loop).
#[derive(Debug, Default, Clone)]
struct RetryCounts {
    /// Every resend; the configured `max_retries` budget bounds these.
    total: u32,
    /// Resends of an empty reply, reasoning-only and fully empty alike, on one shared
    /// count, capped per reply by [`retry_mod::empty_response_max_attempts`]. Counted apart from `total` so a
    /// retry of another kind never spends the empty-response budget, and vice versa.
    empty_response: u32,
    /// Resends of a stalled call, on their own cap ([`retry_mod::IDLE_TIMEOUT_MAX_ATTEMPTS`]) so an earlier retry of
    /// another kind never spends the one resend a stall is owed.
    stalled: u32,
    /// Stated waits of coded refusals this request has taken, for [`SamplerConfig::stated_wait_cap`].
    stated_waited: Duration,
    /// First send of the model call, the start of [`retry_mod::RESEND_WINDOW`].
    first_send_at: Option<tokio::time::Instant>,
    /// Nonempty output suspends the resend window for the current model call.
    output_streamed: bool,
    output: Arc<OutputRetries>,
    blocked_by_output: bool,
}

impl RetryCounts {
    fn can_resend(&self) -> bool {
        !self.blocked_by_output && StepSends::can_resend(&self.output)
    }

    /// Record one resend and return the attempt number its `Retrying` event announces: the kind's own count for an empty response or a stall, else the total.
    fn record_resend(&mut self, empty_response: bool, stalled: bool) -> u32 {
        self.total += 1;
        if empty_response {
            self.empty_response += 1;
            self.empty_response
        } else if stalled {
            self.stalled += 1;
            self.stalled
        } else {
            self.total
        }
    }
}

/// Record one resend and emit its `Retrying` event.
///
/// An empty reply announces the empty-response cap lowered to what the shared configured
/// budget can still fund, so the denominator never promises a resend that cannot happen.
fn announce_resend(
    retry_counts: &mut RetryCounts,
    empty_response: bool,
    configured_max_retries: u32,
    max_retries: u32,
    event_tx: &AccountingEvents,
    request_id: &RequestId,
    err: &SamplingError,
) {
    let stalled = matches!(err, SamplingError::IdleTimeout { .. });
    let attempt = retry_counts.record_resend(empty_response, stalled);
    let max_retries = retry_counts
        .output
        .remaining()
        .map_or(max_retries, |left| max_retries.min(attempt + left));
    let announced = if empty_response {
        retry_mod::empty_response_announced_attempts(
            max_retries,
            retry_counts.empty_response,
            retry_counts.total,
            configured_max_retries,
        )
    } else {
        max_retries
    };
    let announced = match StepSends::remaining() {
        Some(left) => announced.max(attempt + 1).min(attempt.saturating_add(left)),
        None => announced,
    };
    emit_retrying(event_tx, request_id, attempt, announced, err);
}

/// Hand the execution-state liability of the attempt just finished to whatever comes next.
///
/// `resent`: a retry of this request takes the attempt over, so settle it — a superseded
/// attempt is finished work, and leaving it pending makes a turn that recovered on the
/// retry report a partial terminal receipt and fail with `-32603`.
/// Otherwise the attempt is abandoned: it stays unresolved work (so a genuinely failed
/// turn still reports partial) unless the caller resubmits the same logical call.
/// A cancelled request marks nothing: its attempt's effects are unknown, not finished.
/// Durable-write failures only leave the attempt pending, which is the conservative side.
async fn hand_off_attempt(
    resent: bool,
    receipt: &crate::request_accounting::Attempt,
    cancel_token: &CancellationToken,
) -> bool {
    let handed = if resent {
        receipt.supersede_execution().await
    } else if cancel_token.is_cancelled() {
        Ok(())
    } else {
        receipt.abandon_execution().await
    };
    if let Err(error) = handed {
        tracing::warn!(
            target: crate::sampling_log::TARGET,
            %error,
            resent,
            "attempt liability could not be handed off durably"
        );
    }
    resent
}

/// Apply a [`RetryDecision`]. Returns `true` if the loop should continue, `false` if the request is finished (either fatal or emit-to-session).
/// Performs the side-effects of the decision: sleeping, rebuilding the client, stripping images, emitting the `Retrying` event.
#[allow(clippy::too_many_arguments)]
async fn apply_retry_decision(
    err: &SamplingError,
    retry_counts: &mut RetryCounts,
    max_retries: u32,
    retry_policy: &RetryPolicy,
    event_tx: &AccountingEvents,
    request_id: &RequestId,
    request: &mut ConversationRequest,
    client: &mut SamplingClient,
    config: &SamplerConfig,
    cancel_token: &CancellationToken,
    completion: &mut CompletionState,
) -> bool {
    // A per-model `rate_limit_retry_threshold` (config.toml) beats the actor's policy; zero on either never disables the cap
    let rate_limit_threshold = match config
        .rate_limit_retry_threshold
        .unwrap_or(retry_policy.rate_limit_retry_threshold)
    {
        0 => retry_mod::RATE_LIMIT_RETRY_THRESHOLD,
        threshold => threshold,
    };
    // An empty response is judged on its own resend count against its low cap, so an earlier retry of another kind never spends it
    // It still never runs past the configured budget, which bounds every resend of the request
    // `max_retries` becomes the cap here so `Retrying` events and the exhaustion span report the budget actually applied
    let configured_max_retries = max_retries;
    // A think-only reply on Chat Completions has its own, higher cap; `classify_error` holds every other empty reply to the shared one
    let think_only_cap = match err {
        SamplingError::EmptyResponse { context } => {
            retry_mod::empty_response_max_attempts(context.reason, &client.api_backend())
        }
        _ => retry_mod::EMPTY_RESPONSE_MAX_ATTEMPTS,
    };
    // Its resends have their own budget: a configured budget (`FUIGO_MAX_RETRIES`, `max_retries`) of 0 turns them off but never lowers them
    let think_only_budget =
        think_only_cap > retry_mod::EMPTY_RESPONSE_MAX_ATTEMPTS && configured_max_retries > 0;
    let max_retries = if think_only_budget {
        think_only_cap
    } else {
        retry_mod::effective_max_retries(err, configured_max_retries)
    };
    // Unbounded here so the shared-budget stop and the announced denominator follow the think-only cap alone
    let configured_max_retries = if think_only_budget {
        u32::MAX
    } else {
        configured_max_retries
    };
    let empty_response = matches!(err, SamplingError::EmptyResponse { .. });
    let stalled = matches!(err, SamplingError::IdleTimeout { .. });
    let prompt_ended = config
        .dispatch_gate
        .as_ref()
        .is_some_and(|gate| gate.on_refusal(err));
    let remaining = StepSends::remaining();
    completion.image_probe.clear();
    let indexed = err
        .image_parameter()
        .and_then(|parameter| client.image_at_parameter(request, parameter));
    let refused = if prompt_ended || err.is_terminal_refusal() {
        Vec::new()
    } else if let Some(image) = &indexed {
        vec![Arc::clone(image)]
    } else if err.has_image_rejection_code() {
        request
            .items
            .iter()
            .flat_map(|item| item.image_parts())
            .filter_map(|part| match part {
                fuigo_sampling_types::ContentPart::Image { url } => Some(Arc::clone(url)),
                _ => None,
            })
            .collect()
    } else {
        Vec::new()
    };
    if !refused.is_empty() {
        emit_images_stripped(
            event_tx,
            request_id,
            refused.clone(),
            StripReason::RefusedImage,
        );
    }
    let provider_veto = completion.provider_veto || err.forbids_resubmit();
    let image_error = err.is_fixed_by_image_strip() || !refused.is_empty();
    let repeated_image_error =
        (image_error || err.is_likely_body_rejected()) && retry_counts.output.image_repaired();
    let vetoed = prompt_ended
        || provider_veto && !image_error
        || repeated_image_error
        || matches!(err, SamplingError::Cancelled);
    if vetoed {
        retry_counts.output.stop();
    }
    let size_repair = err.is_payload_too_large() || err.is_byte_size_overflow_coded();
    let mut decision = if !retry_counts.can_resend()
        || (empty_response
            || stalled
            || (image_error && !size_repair && configured_max_retries > 0))
            && retry_counts.total + 1 >= configured_max_retries
    {
        RetryDecision::Fatal(clone_error(err))
    } else if !refused.is_empty() && configured_max_retries > 0 {
        RetryDecision::RetryWithImageStrip
    } else if stalled {
        classify_error(
            err,
            retry_counts.stalled,
            configured_max_retries,
            rate_limit_threshold,
        )
    } else if think_only_budget {
        if retry_counts.empty_response + 1 >= max_retries {
            RetryDecision::Fatal(clone_error(err))
        } else {
            RetryDecision::Retry {
                backoff: retry_mod::EMPTY_RESPONSE_RETRY_BACKOFF,
            }
        }
    } else if empty_response {
        classify_error(
            err,
            retry_counts.empty_response,
            configured_max_retries,
            rate_limit_threshold,
        )
    } else {
        // A smaller payload can succeed even when ordinary retries are disabled.
        let cap = if remaining.is_some() && err.is_payload_too_large() {
            max_retries.max(1)
        } else {
            max_retries
        };
        classify_error(err, retry_counts.total, cap, rate_limit_threshold)
    };

    // A capped session ends a refusal whose next stated wait would pass the cap, now and with its own sentence: its client
    // gives up on a silent turn, so a longer wait never reaches its resend. Only waits Flux states count.
    if let Some(cap) = config.stated_wait_cap
        && fuigo_sampling_types::refusal::capped_wait(&err.upstream()).is_some()
        && let RetryDecision::Retry { backoff }
        | RetryDecision::RetryWithBackoff { backoff, .. }
        | RetryDecision::RetryWithClientRebuild { backoff } = &decision
    {
        let wait = *backoff;
        if retry_counts.stated_waited + wait > cap {
            let over = retry_mod::wait_over_error(err);
            if let Some(gate) = config.dispatch_gate.as_ref() {
                gate.on_refusal(&over);
            }
            decision = RetryDecision::Fatal(over);
        } else {
            retry_counts.stated_waited += wait;
        }
    }

    let window = if request.extended_overload_window
        && remaining.is_none()
        && configured_max_retries == retry_mod::DEFAULT_MAX_RETRIES
        && config.stated_wait_cap.is_none()
        && config.rate_limit_retry_threshold.is_none()
        && err.is_overloaded()
        && std::env::var_os("FUIGO_MAX_RETRIES").is_none()
    {
        retry_mod::OVERLOAD_WINDOW
    } else {
        retry_mod::RESEND_WINDOW
    };
    // A shortened wait would resend before the provider is ready.
    if let Some(first) = retry_counts.first_send_at
        && !retry_counts.output_streamed
        && retry_mod::window_applies(err)
        && let RetryDecision::Retry { backoff }
        | RetryDecision::RetryWithBackoff { backoff, .. }
        | RetryDecision::RetryWithClientRebuild { backoff } = &decision
        && first.elapsed() + *backoff > window
    {
        let over = retry_mod::wait_over_error(err);
        if let Some(gate) = config.dispatch_gate.as_ref() {
            gate.on_refusal(&over);
        }
        decision = RetryDecision::Fatal(over);
    }

    // Connection-reset / broken-pipe on body upload often means nginx rejected an oversized payload before responding 413
    // Strip images proactively before any retry of those errors so we don't burn budget re-uploading the same large body
    // Only run when the decision retries
    // A Fatal (budget exhausted) must not mutate the request or tell the user images were "left out of the retry"
    let will_retry = matches!(
        decision,
        RetryDecision::Retry { .. }
            | RetryDecision::RetryWithBackoff { .. }
            | RetryDecision::RetryWithClientRebuild { .. }
    );
    if will_retry && err.is_likely_body_rejected() {
        let stripped_urls = retry_counts.output.repair_images(|| request.strip_images());
        if !stripped_urls.is_empty() {
            tracing::warn!(
                stripped = stripped_urls.len(),
                "stripped {} image(s) before retry (likely nginx 413 via connection reset)",
                stripped_urls.len()
            );
            emit_images_stripped(
                event_tx,
                request_id,
                stripped_urls,
                StripReason::PayloadHeuristic,
            );
        }
    }

    // A 429 stops at the lower of the two caps (`classify_error`), so that is the ceiling `Retrying` shows.
    let announced_max_retries = if err.is_rate_limited() {
        retry_mod::rate_limit_attempts(err, max_retries, rate_limit_threshold)
    } else {
        max_retries
    };
    match decision {
        RetryDecision::Retry { backoff } | RetryDecision::RetryWithBackoff { backoff, .. } => {
            announce_resend(
                retry_counts,
                empty_response,
                configured_max_retries,
                announced_max_retries,
                event_tx,
                request_id,
                err,
            );
            if sleep_or_cancel(backoff, cancel_token).await {
                true
            } else {
                handle_cancellation(event_tx, request_id, completion);
                false
            }
        }
        RetryDecision::RetryWithImageStrip => {
            // A body refused as too large loses the oldest pictures only, as many as it takes; any other image error loses all
            let stripped_urls = retry_counts.output.repair_images(|| {
                if !refused.is_empty() {
                    request.strip_image_instances(&refused)
                } else if size_repair {
                    let cap = config
                        .max_request_bytes
                        .unwrap_or_else(|| config.api_backend.default_max_request_bytes());
                    request.strip_oldest_images_to_fit(
                        usize::try_from(cap.get()).unwrap_or(usize::MAX),
                    )
                } else {
                    request.strip_images()
                }
            });
            if provider_veto {
                retry_counts.output.stop();
            }
            if stripped_urls.is_empty() {
                // Nothing left to strip; upgrade to fatal.
                let terminal_event_queued =
                    emit_failed_with_veto(event_tx, request_id, err, completion.provider_veto);
                send_completion(completion, Err(clone_error(err)), terminal_event_queued);
                return false;
            }
            let reason = if err.has_image_rejection_code()
                && indexed.is_none()
                && err.upstream().http_status == Some(400)
                && stripped_urls.iter().all(|url| url == &stripped_urls[0])
            {
                Some(StripReason::ServerRejected)
            } else if refused.is_empty() {
                if !size_repair
                    && err.explicitly_rejects_image_in_message()
                    && matches!(err.upstream().http_status, Some(400 | 422))
                    && stripped_urls.iter().all(|url| url == &stripped_urls[0])
                {
                    completion.image_probe.clone_from(&stripped_urls);
                }
                Some(StripReason::PayloadHeuristic)
            } else {
                None
            };
            tracing::warn!(
                stripped = stripped_urls.len(),
                "stripped {} image(s) after an image-related error; retrying without them",
                stripped_urls.len()
            );
            if let Some(reason) = reason {
                emit_images_stripped(event_tx, request_id, stripped_urls, reason);
            }
            announce_resend(
                retry_counts,
                empty_response,
                configured_max_retries,
                announced_max_retries,
                event_tx,
                request_id,
                err,
            );
            true
        }
        RetryDecision::RetryWithClientRebuild { backoff } => {
            announce_resend(
                retry_counts,
                empty_response,
                configured_max_retries,
                announced_max_retries,
                event_tx,
                request_id,
                err,
            );
            if !sleep_or_cancel(backoff, cancel_token).await {
                handle_cancellation(event_tx, request_id, completion);
                return false;
            }

            // Rebuild client with HTTP/1.1 fallback to escape poisoned HTTP/2 connection pools
            let mut http1_config = config.clone();
            http1_config.force_http1 = true;
            match SamplingClient::new(http1_config) {
                Ok(fresh) => {
                    *client = fresh;
                    tracing::info!("rebuilt sampling client with HTTP/1.1 fallback for retry");
                }
                Err(rebuild_err) => {
                    tracing::warn!(
                        error = %rebuild_err,
                        "failed to rebuild HTTP/1.1 client for retry; reusing existing client"
                    );
                }
            }
            true
        }
        RetryDecision::EmitToSession(emitted_err) => {
            let terminal_event_queued = emit_failed(event_tx, request_id, &emitted_err);
            send_completion(completion, Err(emitted_err), terminal_event_queued);
            false
        }
        RetryDecision::Fatal(mut fatal_err) => {
            // A provider veto ends the request independently of the attempt count.
            let next_attempt = retry_counts.total + 1;
            let budget_exhausted = !vetoed
                && ((retry_counts.blocked_by_output || retry_counts.output.remaining() == Some(0))
                    && err.is_retryable()
                    || if err.is_rate_limited() {
                        next_attempt
                            >= retry_mod::rate_limit_attempts(
                                err,
                                max_retries,
                                rate_limit_threshold,
                            )
                    } else if empty_response {
                        retry_counts.empty_response + 1 >= max_retries
                            || next_attempt >= configured_max_retries
                    } else {
                        err.is_retryable() && next_attempt >= max_retries
                    });
            if budget_exhausted {
                let exhausted_span = tracing::info_span!(
                    "http.retries_exhausted",
                    total_attempts = next_attempt as i64,
                    model = %config.model,
                    error = %err,
                    status_code = tracing::field::Empty,
                );
                let status_code = match err {
                    SamplingError::Api { status, .. } => Some(status.as_u16()),
                    SamplingError::Http(e) => e.status().map(|s| s.as_u16()),
                    _ => None,
                };
                if let Some(status) = status_code {
                    exhausted_span.record("status_code", status as i64);
                }
                exhausted_span.in_scope(|| {});
            }
            // Stamp what the shared empty-response budget spent (the original plus its resends).
            // The shell reports the give-up as an exhaustion that names the attempts, like the
            // rate-limit path, instead of a bare failure that never mentions the cap the user
            // just watched climb. Only the retry loop knows the count, so it travels with the error.
            if let SamplingError::EmptyResponse { context } = &mut fatal_err {
                context.attempts = Some(retry_counts.empty_response + 1);
            }
            let terminal_event_queued =
                emit_failed_with_veto(event_tx, request_id, &fatal_err, completion.provider_veto);
            send_completion(completion, Err(fatal_err), terminal_event_queued);
            false
        }
    }
}

/// Hash of a response's reasoning text, or `None` when it carries none (an encrypted-only reasoning item, for one).
fn reasoning_hash(response: &ConversationResponse) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut any = false;
    for item in response.reasoning_items() {
        let text = fuigo_sampling_types::reasoning_item_text(item);
        any |= !text.is_empty();
        text.hash(&mut hasher);
    }
    any.then(|| hasher.finish())
}

/// Whether `apply_retry_decision` ends the request on this empty reply instead of resending it (its empty-response budget, mirrored).
fn empty_resends_spent(
    err: &SamplingError,
    retry_counts: &RetryCounts,
    configured_max_retries: u32,
    empty_cap: u32,
) -> bool {
    if empty_cap > retry_mod::EMPTY_RESPONSE_MAX_ATTEMPTS {
        retry_counts.empty_response + 1 >= empty_cap
    } else {
        retry_counts.empty_response + 1
            >= retry_mod::effective_max_retries(err, configured_max_retries)
            || retry_counts.total + 1 >= configured_max_retries
    }
}

/// Whether a think-only reply may be resent after `empty_resends_used` empty-reply resends.
/// Resends inside [`retry_mod::EMPTY_RESPONSE_MAX_ATTEMPTS`] are unchanged; the extra ones need an attempt that streamed
/// no visible text or tool-call fragment, and less than [`retry_mod::THINK_ONLY_EXTRA_RESEND_WINDOW`] since the first think-only reply.
fn think_only_resend_allowed(
    empty_resends_used: u32,
    streamed_output: bool,
    since_first_think_only: Duration,
) -> bool {
    empty_resends_used + 1 < retry_mod::EMPTY_RESPONSE_MAX_ATTEMPTS
        || (!streamed_output && since_first_think_only < retry_mod::THINK_ONLY_EXTRA_RESEND_WINDOW)
}

async fn sleep_or_cancel(duration: Duration, cancel_token: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => false,
        _ = tokio::time::sleep(duration) => true,
    }
}

/// Run a single attempt: build the raw stream, drive it through the matching L2 transform, and forward all non-terminal events to `event_tx`.
/// Captures the rich `SamplingError` from the underlying raw stream so the retry loop can classify it accurately.
///
/// `doom_check` is the doom-loop policy while the resample budget lasts.
/// `None` disarms the mid-stream abort and the terminal confidence check so the attempt completes and its response can be accepted.
/// Races the attempt's stream construction (which can sit at the dispatch gate while the session is parked) against
/// `cancel_token`, so a cancelled call ends without ever dispatching.
async fn init_or_cancel<T>(
    init: impl std::future::Future<Output = SamplingResult<T>>,
    cancel_token: &CancellationToken,
) -> Result<T, AttemptOutcome> {
    tokio::select! {
        biased;
        () = cancel_token.cancelled() => Err(AttemptOutcome::Cancelled),
        result = init => result.map_err(|error| AttemptOutcome::InitFailed { error }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_one_attempt(
    client: &SamplingClient,
    request: ConversationRequest,
    request_id: RequestId,
    idle_timeout: Duration,
    event_tx: &AccountingEvents,
    cancel_token: &CancellationToken,
    doom_check: Option<fuigo_sampling_types::DoomLoopRecoveryPolicy>,
    output_observed: Arc<AtomicBool>,
    streamed: &mut bool,
) -> AttemptOutcome {
    let length_policy = request.length_policy;
    match client.api_backend() {
        ApiBackend::ChatCompletions => {
            let (raw, metadata) =
                match init_or_cancel(client.conversation_stream(request), cancel_token).await {
                    Ok(pair) => pair,
                    Err(outcome) => return outcome,
                };
            let (teed, captured) = tee_errors(raw);
            let l2 = client.chat_events(teed, metadata, request_id.clone(), idle_timeout);
            drive_l2(
                l2,
                request_id,
                event_tx,
                cancel_token,
                captured,
                None,
                FailedResponseCapture::default(),
                output_observed,
                streamed,
                length_policy,
            )
            .await
        }
        ApiBackend::Responses => {
            let client_tools = crate::stream::ClientTools::of_request(&request.tools);
            let ((raw, metadata, doom_loop), retry_headers) = match init_or_cancel(
                client.conversation_stream_responses_with_retry_headers(request),
                cancel_token,
            )
            .await
            {
                Ok(parts) => parts,
                Err(outcome) => return outcome,
            };
            if doom_check.is_none()
                && let Some(collector) = &doom_loop
            {
                collector.disarm_abort();
            }
            let (teed, captured) = tee_errors(raw);
            // Only an armed attempt can replay its failed turn, so only an armed attempt pays for buffering it
            let failed_response = if doom_check.is_some() {
                FailedResponseCapture::armed()
            } else {
                FailedResponseCapture::default()
            };
            let l2 = stream_responses_tracked(
                teed,
                metadata,
                request_id.clone(),
                idle_timeout,
                doom_loop,
                Arc::clone(&output_observed),
                failed_response.clone(),
                client_tools,
                retry_headers,
            );
            drive_l2(
                l2,
                request_id,
                event_tx,
                cancel_token,
                captured,
                doom_check,
                failed_response,
                output_observed,
                streamed,
                length_policy,
            )
            .await
        }
        ApiBackend::Messages => {
            let (raw, metadata) =
                match init_or_cancel(client.conversation_stream_messages(request), cancel_token)
                    .await
                {
                    Ok(pair) => pair,
                    Err(outcome) => return outcome,
                };
            let (teed, captured) = tee_errors(raw);
            let l2 = stream_messages(teed, metadata, request_id.clone(), idle_timeout);
            drive_l2(
                l2,
                request_id,
                event_tx,
                cancel_token,
                captured,
                None,
                FailedResponseCapture::default(),
                output_observed,
                streamed,
                length_policy,
            )
            .await
        }
    }
}

/// Captured-error cell shared between the tee adapter and the per-request task.
type ErrorCell = Arc<Mutex<Option<SamplingError>>>;

/// Wrap a raw chunk stream so its first error is captured into a shared cell.
/// The wrapped stream still yields the original `Result<T, SamplingError>` items unchanged.
/// The L2 transform sees them and converts them to `SamplingErrorInfo` for events.
fn tee_errors<'a, T: Send + 'a>(
    raw: BoxStream<'a, SamplingResult<T>>,
) -> (BoxStream<'a, SamplingResult<T>>, ErrorCell) {
    let cell: ErrorCell = Arc::new(Mutex::new(None));
    let cell_clone = Arc::clone(&cell);
    let teed = raw
        .map(move |item| {
            if let Err(ref e) = item
                && let Ok(mut guard) = cell_clone.lock()
                && guard.is_none()
            {
                // Capture only the first error; subsequent errors on a torn-down stream are usually secondary effects of the same disconnect
                *guard = Some(clone_error(e));
            }
            item
        })
        .boxed();
    (teed, cell)
}

/// Drive an L2 event stream: forward non-terminal events to `event_tx` and watch `cancel_token`.
/// The returned `AttemptOutcome` comes from the terminal event (or cancellation).
/// `doom_check`, when set, turns a completed response carrying confident doom-loop signals into a retryable failure.
/// This is a second check behind the mid-stream abort.
#[allow(clippy::too_many_arguments)]
async fn drive_l2(
    l2: impl futures_util::Stream<Item = SamplingEvent>,
    request_id: RequestId,
    event_tx: &AccountingEvents,
    cancel_token: &CancellationToken,
    captured: ErrorCell,
    doom_check: Option<fuigo_sampling_types::DoomLoopRecoveryPolicy>,
    failed_response: FailedResponseCapture,
    output_observed: Arc<AtomicBool>,
    streamed: &mut bool,
    length_policy: fuigo_sampling_types::LengthPolicy,
) -> AttemptOutcome {
    let mut l2 = pin!(l2);
    let mut doom_loop_signals = Vec::new();
    let mut streamed_output = false;
    let mut await_first_output_span = Some(tracing::info_span!("sampling.await_first_output"));
    loop {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                return AttemptOutcome::Cancelled;
            }
            next = l2.next() => match next {
                Some(SamplingEvent::Completed { response, metrics, .. }) => {
                    event_tx.ledger.lock().expect("accounting ledger").terminal(&response);
                    output_observed.store(true, Ordering::Relaxed);
                    await_first_output_span.take();
                    let mut all_triggers = Vec::new();
                    merge_signal_labels(
                        &mut all_triggers,
                        response.doom_loop_signals.iter().map(|signal| &signal.raw),
                    );
                    if !all_triggers.is_empty() {
                        let _ = event_tx.send(SamplingEvent::DoomLoopSignals {
                            request_id: request_id.clone(),
                            triggers: all_triggers.clone(),
                        });
                    }
                    let content_filtered = response.stop_reason
                        == Some(fuigo_sampling_types::StopReason::ContentFilter);
                    if !content_filtered && let Some(policy) = doom_check {
                        let triggers = policy.confident_triggers(&response.doom_loop_signals);
                        if !triggers.is_empty() {
                            return AttemptOutcome::Failed {
                                error: SamplingError::DoomLoopDetected {
                                    triggers,
                                    aborted_at_chunk: None,
                                },
                                doom_loop_signals: all_triggers,
                                recovery_items: failed_response.take_items(),
                            };
                        }
                    }
                    // Fail-vs-salvage is centralized in `apply_length_policy`; detector metadata survives a failing verdict
                    // A salvaged response has no empty reason, so it falls through to `Completed` below
                    let response =
                        match crate::client::apply_length_policy(length_policy, *response) {
                            Ok(response) => Box::new(response),
                            Err(error) => {
                                return AttemptOutcome::Failed {
                                    error,
                                    doom_loop_signals: all_triggers,
                                    recovery_items: Vec::new(),
                                };
                            }
                        };
                    if !content_filtered && let Some(reason) = response.empty_reason() {
                        let context = build_empty_context(reason, &response);
                        return AttemptOutcome::Empty {
                            context,
                            doom_loop_signals: all_triggers,
                            streamed_output,
                            reasoning_hash: reasoning_hash(&response),
                        };
                    }
                    return AttemptOutcome::Completed { response, metrics };
                }
                Some(SamplingEvent::Failed { error: info, .. }) => {
                    await_first_output_span.take();
                    let raw = captured
                        .lock()
                        .ok()
                        .and_then(|mut g| g.take());
                    let error = raw.unwrap_or_else(|| synthesize_from_info(&info));
                    let recovery_items = if matches!(error, SamplingError::DoomLoopDetected { .. }) {
                        failed_response.take_items()
                    } else {
                        Vec::new()
                    };
                    return AttemptOutcome::Failed {
                        error,
                        doom_loop_signals,
                        recovery_items,
                    };
                }
                Some(SamplingEvent::DoomLoopSignals { triggers, .. }) => {
                    merge_signal_labels(&mut doom_loop_signals, triggers.iter().cloned());
                    let _ = event_tx.send(SamplingEvent::DoomLoopSignals {
                        request_id: request_id.clone(),
                        triggers,
                    });
                }
                Some(other) => {
                    let answer_output = match &other {
                        SamplingEvent::ChannelToken {
                            channel: SamplingChannel::Text,
                            text,
                            ..
                        } => !text.is_empty(),
                        SamplingEvent::ToolCallDelta { .. }
                        | SamplingEvent::BackendToolCallStarted { .. }
                        | SamplingEvent::BackendToolCallCompleted { .. } => true,
                        _ => false,
                    };
                    streamed_output |= answer_output;
                    *streamed |= answer_output
                        || matches!(&other, SamplingEvent::ChannelToken { text, .. } if !text.is_empty());
                    if matches!(
                        other,
                        SamplingEvent::FirstToken { .. }
                            | SamplingEvent::ChannelToken { .. }
                            | SamplingEvent::ToolCallDelta { .. }
                            | SamplingEvent::BackendToolCallStarted { .. }
                            | SamplingEvent::BackendToolCallCompleted { .. }
                    ) {
                        output_observed.store(true, Ordering::Relaxed);
                        await_first_output_span.take();
                    }
                    let _ = event_tx.send(retag(other, &request_id));
                }
                None => {
                    // L2 streams always terminate with Completed or Failed
                    // Reaching None means the producer was dropped without termination; treat it as a synthetic transport error
                    return AttemptOutcome::Failed {
                        error: SamplingError::EventStreamError(
                            "stream dropped without terminal event".to_string(),
                        ),
                        doom_loop_signals,
                        recovery_items: Vec::new(),
                    };
                }
            }
        }
    }
}

fn merge_attempt_usage(total: &mut Option<TokenUsage>, attempt: Option<TokenUsage>) {
    let Some(attempt) = attempt else { return };
    match total {
        Some(total) => total.saturating_add_assign(&attempt),
        None => *total = Some(attempt),
    }
}

fn sum_cost_ticks(total: Option<i64>, attempt: Option<i64>) -> Option<i64> {
    match (total, attempt) {
        (Some(total), Some(attempt)) => Some(total.saturating_add(attempt)),
        (known @ Some(_), None) | (None, known @ Some(_)) => known,
        (None, None) => None,
    }
}

/// Re-tag a forwarded event with the canonical request_id.
/// The L2 transform tags events with the id we passed in, so this is usually a no-op; keeping the helper makes the data-flow explicit.
fn retag(event: SamplingEvent, _request_id: &RequestId) -> SamplingEvent {
    event
}

/// Reconstruct a [`SamplingError`] from a [`SamplingErrorInfo`] when there is no captured raw error in the cell.
/// The L2 transform fires synthesised Failed events for idle timeouts, `ResponseFailed`, and server error events.
pub(crate) fn synthesize_from_info(info: &SamplingErrorInfo) -> SamplingError {
    match info.kind {
        SamplingErrorKind::IdleTimeout => SamplingError::IdleTimeout {
            elapsed_secs: info
                .message
                .split_whitespace()
                .find_map(|tok| tok.strip_suffix('s').and_then(|n| n.parse::<u64>().ok()))
                .unwrap_or(0),
        },
        SamplingErrorKind::ChatgptRouteClosed => {
            SamplingError::ChatgptRouteClosed(info.upstream().http_status)
        }
        SamplingErrorKind::ChatgptSignInRefused => {
            SamplingError::ChatgptSignInRefused(info.upstream().http_status)
        }
        SamplingErrorKind::Auth => SamplingError::Auth {
            message: info.message.clone(),
            credential: info.credential,
            status: info.upstream().http_status.unwrap_or(0),
            upstream: info.upstream(),
        },
        // Must stay Serialization: EventStreamError is retryable, and a response-parse failure is deterministic on retry
        // `info.message` is the variant's rendered Display, so rebuild via the constructor that owns the prefix-stripping
        SamplingErrorKind::Serialization => {
            SamplingError::serialization_from_rendered(&info.message)
        }
        SamplingErrorKind::Http => SamplingError::EventStreamError(info.message.clone()),
        SamplingErrorKind::Api | SamplingErrorKind::RateLimited => {
            let status = info
                .status_code
                .and_then(|c| reqwest::StatusCode::from_u16(c).ok())
                .unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
            SamplingError::Api {
                status,
                message: info.message.clone(),
                model_metadata: info.model_metadata.clone(),
                retry_after_secs: info.retry_after_secs,
                should_retry: info.should_retry,
                error_code: info.error_code.clone(),
                upstream_state: info.upstream_state.clone(),
                upstream_type: info.upstream_type.clone(),
                upstream_details: info.upstream_details.clone(),
            }
        }
        SamplingErrorKind::EmptyResponse => {
            if let Some(ctx) = &info.empty_response_context {
                SamplingError::EmptyResponse {
                    context: ctx.clone(),
                }
            } else {
                SamplingError::EventStreamError(info.message.clone())
            }
        }
        SamplingErrorKind::MaxTokensTruncation => SamplingError::MaxTokensTruncation,
        SamplingErrorKind::DoomLoopDetected => SamplingError::DoomLoopDetected {
            triggers: info.doom_loop_triggers.clone().unwrap_or_default(),
            aborted_at_chunk: info.doom_loop_aborted_at_chunk,
        },
        SamplingErrorKind::Cancelled => crate::events::request_cancelled_error(),
    }
}

/// Build an [`EmptyResponseContext`] from a completed-but-empty response.
fn build_empty_context(
    reason: fuigo_sampling_types::EmptyReason,
    response: &ConversationResponse,
) -> EmptyResponseContext {
    let had_reasoning = response
        .reasoning_items()
        .any(|r| !r.summary.is_empty() || r.content.is_some() || r.encrypted_content.is_some());
    let (content_len, tool_call_count, model, first_choice_seen) = match response.assistant() {
        Some(a) => (
            a.content.len(),
            a.tool_calls.len(),
            a.model_id.clone().unwrap_or_default(),
            // If model_id is set, the L2 saw at least one choice.
            a.model_id.is_some(),
        ),
        None => (0, 0, String::new(), false),
    };

    let finish_reason = response.stop_reason.map(|sr| sr.as_str().to_owned());
    let (completion_tokens, reasoning_tokens, prompt_tokens) = response
        .usage
        .as_ref()
        .map(|u| {
            (
                Some(u.completion_tokens),
                Some(u.reasoning_tokens),
                Some(u.prompt_tokens),
            )
        })
        .unwrap_or((None, None, None));

    EmptyResponseContext {
        reason,
        had_reasoning,
        content_len,
        tool_call_count,
        finish_reason,
        completion_tokens,
        reasoning_tokens,
        prompt_tokens,
        model,
        first_choice_seen,
        // Per-attempt context: only the terminal classification knows what the budget spent.
        attempts: None,
    }
}

fn emit_failed(event_tx: &AccountingEvents, request_id: &RequestId, err: &SamplingError) -> bool {
    emit_failed_with_veto(event_tx, request_id, err, false)
}

fn emit_failed_with_veto(
    event_tx: &AccountingEvents,
    request_id: &RequestId,
    err: &SamplingError,
    veto: bool,
) -> bool {
    let mut info = SamplingErrorInfo::from(err);
    if veto {
        info.should_retry = Some(false);
        info.is_retryable = false;
    }
    event_tx
        .send(SamplingEvent::Failed {
            request_id: request_id.clone(),
            error: info,
        })
        .is_ok()
}

fn emit_retrying(
    event_tx: &AccountingEvents,
    request_id: &RequestId,
    attempt: u32,
    max_retries: u32,
    err: &SamplingError,
) {
    let info = SamplingErrorInfo::from(err);
    let _ = event_tx.send(SamplingEvent::Retrying {
        upstream: info.upstream(),
        request_id: request_id.clone(),
        attempt,
        max_retries,
        kind: info.kind,
        reason: err.detail_with_causes(),
        doom_loop_triggers: info.doom_loop_triggers,
        doom_loop_aborted_at_chunk: info.doom_loop_aborted_at_chunk,
    });
}

fn emit_images_stripped(
    event_tx: &AccountingEvents,
    request_id: &RequestId,
    stripped_urls: Vec<std::sync::Arc<str>>,
    reason: StripReason,
) {
    let _ = event_tx.send(SamplingEvent::ImagesStripped {
        request_id: request_id.clone(),
        stripped_urls,
        reason,
    });
}

fn handle_cancellation(
    event_tx: &AccountingEvents,
    request_id: &RequestId,
    completion: &mut CompletionState,
) {
    // No status code, no upstream API error: this is a client-side termination, typed `Cancelled` so clients see `error_kind: cancelled`
    let info = SamplingErrorInfo {
        kind: SamplingErrorKind::Cancelled,
        status_code: None,
        message: crate::events::REQUEST_CANCELLED_MESSAGE.to_string(),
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
        credential: SentCredential::Unknown,
    };
    let terminal_event_queued = event_tx
        .send(SamplingEvent::Failed {
            request_id: request_id.clone(),
            error: info,
        })
        .is_ok();
    send_completion(
        completion,
        Err(crate::events::request_cancelled_error()),
        terminal_event_queued,
    );
}

fn send_completion(
    completion: &mut CompletionState,
    result: SamplingResultWithMetrics,
    terminal_event_queued: bool,
) {
    completion.send(result, terminal_event_queued);
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuigo_sampling_types::ApiErrorCode;
    use futures_util::stream;

    #[tokio::test]
    async fn failed_http_usage_is_added_to_the_accepted_answer_once() {
        use axum::{Router, http::StatusCode, routing::post};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let failed = Arc::new(AtomicBool::new(false));
        let peer = Router::new().route(
            "/chat/completions",
            post(move || {
                let failed = Arc::clone(&failed);
                async move {
                    if !failed.swap(true, Ordering::Relaxed) {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [("content-type", "application/json"), ("retry-after", "1")],
                            r#"{"error":{"message":"Temporary failure"},"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15,"cost_in_usd_ticks":9}}"#,
                        )
                    } else {
                        (
                            StatusCode::OK,
                            [("content-type", "text/event-stream"), ("retry-after", "1")],
                            concat!(
                                "data: ",
                                r#"{"id":"answer","object":"chat.completion.chunk","created":0,"model":"local","choices":[{"index":0,"delta":{"content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":5,"total_tokens":25,"cost_in_usd_ticks":16}}"#,
                                "\n\ndata: [DONE]\n\n",
                            ),
                        )
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, peer).await.unwrap() });
        let (events, _rx) = mpsc::unbounded_channel();
        let sampler = crate::SamplerActor::spawn(
            SamplerConfig {
                base_url,
                model: "local".into(),
                api_backend: ApiBackend::ChatCompletions,
                max_retries: Some(2),
                ..Default::default()
            },
            RetryPolicy::default(),
            events,
        );
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            sampler.submit_and_collect_with_metadata(
                RequestId::random(),
                ConversationRequest::from_items(vec![
                    fuigo_sampling_types::ConversationItem::user("hi"),
                ]),
            ),
        )
        .await
        .unwrap();
        server.abort();

        let (response, metrics) = result.result.unwrap();
        assert_eq!(response.usage.unwrap().total_tokens, 40);
        assert_eq!(response.cost_usd_ticks, Some(25));
        assert_eq!(metrics.last_attempt_total_tokens, Some(25));
        assert_eq!(result.accounting.usage.unwrap().total_tokens, 40);
        assert!(!result.accounting.unknown_liability);
    }

    fn accounting_report(request_id: &RequestId, tokens: u32) -> SamplingEvent {
        SamplingEvent::AttemptAccounting {
            request_id: request_id.clone(),
            accounting: AttemptAccounting {
                usage: Some(TokenUsage {
                    total_tokens: tokens,
                    ..Default::default()
                }),
                cost_usd_ticks: Some(i64::from(tokens)),
                unknown_liability: true,
                ..Default::default()
            },
        }
    }

    async fn drive_accounting_attempt(
        events: Vec<SamplingEvent>,
        tx: &AccountingEvents,
        cancel: &CancellationToken,
    ) -> AttemptOutcome {
        tx.ledger.lock().unwrap().begin_attempt();
        drive_l2(
            stream::iter(events),
            RequestId::from("accounting"),
            tx,
            cancel,
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            &mut false,
            fuigo_sampling_types::LengthPolicy::Fail,
        )
        .await
    }

    #[tokio::test]
    async fn accounting_failed_retries_keep_latest_snapshots_before_terminal_failure() {
        let id = RequestId::from("accounting");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let tx = AccountingEvents::new(tx);
        for (first, latest) in [(10, 20), (30, 40)] {
            let outcome = drive_accounting_attempt(
                vec![
                    accounting_report(&id, first),
                    accounting_report(&id, latest),
                ],
                &tx,
                &CancellationToken::new(),
            )
            .await;
            assert!(matches!(outcome, AttemptOutcome::Failed { .. }));
        }
        assert!(emit_failed(
            &tx,
            &id,
            &SamplingError::EventStreamError("final".into())
        ));
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let SamplingEvent::AttemptAccounting { accounting, .. } = &events[events.len() - 2] else {
            panic!("aggregate must immediately precede Failed");
        };
        assert_eq!(accounting.usage.as_ref().unwrap().total_tokens, 60);
        assert_eq!(accounting.cost_usd_ticks, Some(60));
        assert!(accounting.unknown_liability);
        assert!(matches!(events.last(), Some(SamplingEvent::Failed { .. })));
    }

    #[tokio::test]
    async fn accounting_partial_then_success_retains_prior_and_accepted_identity() {
        let id = RequestId::from("accounting");
        let (tx, _rx) = mpsc::unbounded_channel();
        let tx = AccountingEvents::new(tx);
        drive_accounting_attempt(
            vec![accounting_report(&id, 20)],
            &tx,
            &CancellationToken::new(),
        )
        .await;
        let mut response = completed_response(None, "accepted");
        response.usage = Some(TokenUsage {
            total_tokens: 40,
            ..Default::default()
        });
        response.cost_usd_ticks = Some(40);
        response.message_id = Some("accepted-id".into());
        let outcome = drive_accounting_attempt(
            vec![
                accounting_report(&id, 30),
                SamplingEvent::Completed {
                    request_id: id,
                    response: Box::new(response),
                    metrics: Default::default(),
                },
            ],
            &tx,
            &CancellationToken::new(),
        )
        .await;
        let AttemptOutcome::Completed { response, .. } = outcome else {
            panic!("accepted response");
        };
        assert_eq!(response.message_id.as_deref(), Some("accepted-id"));
        // Context-pressure validation must use this last-attempt value, not the
        // cumulative billing snapshot (60 below).
        assert_eq!(response.usage.as_ref().unwrap().total_tokens, 40);
        assert_eq!(response.assistant().unwrap().content.as_ref(), "accepted");
        let total = tx.snapshot();
        assert_eq!(total.usage.unwrap().total_tokens, 60);
        assert_eq!(total.cost_usd_ticks, Some(60));
        assert!(total.unknown_liability);
    }

    /// A cancelled request tells the session it was cancelled: the Failed event and the completion both classify as `Cancelled`.
    /// Before, the event said `api` and the completion said `auth`, so a client saw a generic or auth failure for a cancel.
    #[tokio::test]
    async fn cancellation_reports_the_cancelled_kind_on_event_and_completion() {
        let id = RequestId::from("cancelled");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let tx = AccountingEvents::new(tx);
        let (completion_tx, completion_rx) = tokio::sync::oneshot::channel();
        handle_cancellation(&tx, &id, &mut CompletionState::new(Some(completion_tx)));
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let Some(SamplingEvent::Failed { error, .. }) = events.last() else {
            panic!("cancellation must end with a Failed event, got {events:?}");
        };
        assert_eq!(error.kind, SamplingErrorKind::Cancelled);
        assert_eq!(error.kind.as_str(), "cancelled");
        assert_eq!(error.status_code, None);
        assert!(!error.is_retryable);
        let completion = completion_rx.await.expect("completion delivered");
        let Err(err) = completion.result else {
            panic!("a cancelled request has no response");
        };
        assert_eq!(
            SamplingErrorInfo::from(&err).kind,
            SamplingErrorKind::Cancelled
        );
    }

    #[tokio::test]
    async fn accounting_cancellation_retains_prior_and_partial_and_missing_usage() {
        let id = RequestId::from("accounting");
        let (tx, mut rx) = mpsc::unbounded_channel();
        let tx = AccountingEvents::new(tx);
        drive_accounting_attempt(
            vec![accounting_report(&id, 20)],
            &tx,
            &CancellationToken::new(),
        )
        .await;
        tx.ledger.lock().unwrap().begin_attempt();
        tx.send(accounting_report(&id, 30)).unwrap();
        tx.send(accounting_report(&id, 40)).unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = drive_l2(
            stream::pending(),
            id.clone(),
            &tx,
            &cancel,
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            &mut false,
            fuigo_sampling_types::LengthPolicy::Fail,
        )
        .await;
        assert!(matches!(outcome, AttemptOutcome::Cancelled));
        handle_cancellation(&tx, &id, &mut CompletionState::new(None));
        let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let SamplingEvent::AttemptAccounting { accounting, .. } = &events[events.len() - 2] else {
            panic!("final accounting");
        };
        assert_eq!(accounting.cost_usd_ticks, Some(60));
        assert_eq!(accounting.usage.as_ref().unwrap().total_tokens, 60);
        assert!(accounting.unknown_liability);
        assert!(matches!(events.last(), Some(SamplingEvent::Failed { .. })));

        let mut ledger = AccountingLedger::default();
        ledger.begin_attempt();
        ledger.terminal(&completed_response(None, "usage missing"));
        assert!(ledger.snapshot().unknown_liability);
        assert!(ledger.snapshot().usage.is_none());
    }

    fn completed_response(
        stop_reason: Option<fuigo_sampling_types::StopReason>,
        content: &str,
    ) -> ConversationResponse {
        ConversationResponse {
            items: vec![fuigo_sampling_types::ConversationItem::assistant(content)],
            stop_reason,
            usage: None,
            cost_usd_ticks: None,
            message_chunks_emitted: u64::from(!content.is_empty()),
            doom_loop_signals: vec![fuigo_sampling_types::doom_loop::DoomLoopSignal::parse(
                "exact_repetition:42x3@thinking",
            )],
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        }
    }

    fn length_completed_event(text: &str) -> SamplingEvent {
        let mut response = completed_response(Some(fuigo_sampling_types::StopReason::Length), text);
        response.doom_loop_signals.clear();
        SamplingEvent::Completed {
            request_id: RequestId::random(),
            response: Box::new(response),
            metrics: Default::default(),
        }
    }

    async fn drive_length_event(
        event: SamplingEvent,
        policy: fuigo_sampling_types::LengthPolicy,
    ) -> AttemptOutcome {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let event_tx = AccountingEvents::new(event_tx);
        drive_l2(
            stream::iter([event]),
            RequestId::random(),
            &event_tx,
            &CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            &mut false,
            policy,
        )
        .await
    }

    async fn terminal_outcome(response: ConversationResponse) -> AttemptOutcome {
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let event_tx = AccountingEvents::new(event_tx);
        drive_l2(
            stream::iter([SamplingEvent::Completed {
                request_id: RequestId::from("terminal-signals"),
                response: Box::new(response),
                metrics: InferenceLatencyStats::default(),
            }]),
            RequestId::from("terminal-signals"),
            &event_tx,
            &CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            &mut false,
            fuigo_sampling_types::LengthPolicy::Fail,
        )
        .await
    }

    #[tokio::test]
    async fn length_and_empty_outcomes_retain_terminal_detector_signals() {
        let length = terminal_outcome(completed_response(
            Some(fuigo_sampling_types::StopReason::Length),
            "truncated",
        ))
        .await;
        assert!(matches!(
            length,
            AttemptOutcome::Failed {
                doom_loop_signals,
                ..
            } if doom_loop_signals == ["exact_repetition:42x3@thinking".to_string()]
        ));

        let empty = terminal_outcome(completed_response(None, "")).await;
        assert!(matches!(
            empty,
            AttemptOutcome::Empty {
                doom_loop_signals,
                ..
            } if doom_loop_signals == ["exact_repetition:42x3@thinking".to_string()]
        ));
    }

    #[tokio::test]
    async fn terminal_detector_signals_are_bounded_before_forwarding() {
        use crate::doom_loop::{MAX_COLLECTED_DOOM_LOOP_SIGNALS, MAX_DOOM_LOOP_SIGNAL_BYTES};

        let mut response =
            completed_response(Some(fuigo_sampling_types::StopReason::Length), "truncated");
        response.doom_loop_signals =
            std::iter::once(fuigo_sampling_types::doom_loop::DoomLoopSignal::parse(
                &"x".repeat(MAX_DOOM_LOOP_SIGNAL_BYTES + 1),
            ))
            .chain((0..MAX_COLLECTED_DOOM_LOOP_SIGNALS + 20).map(|index| {
                fuigo_sampling_types::doom_loop::DoomLoopSignal::parse(&format!(
                    "unknown_{index}@thinking"
                ))
            }))
            .collect();

        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_tx = AccountingEvents::new(event_tx);
        let outcome = drive_l2(
            stream::iter([SamplingEvent::Completed {
                request_id: RequestId::from("bounded-terminal-signals"),
                response: Box::new(response),
                metrics: InferenceLatencyStats::default(),
            }]),
            RequestId::from("bounded-terminal-signals"),
            &event_tx,
            &CancellationToken::new(),
            Arc::new(Mutex::new(None)),
            None,
            FailedResponseCapture::default(),
            Arc::new(AtomicBool::new(false)),
            &mut false,
            fuigo_sampling_types::LengthPolicy::Fail,
        )
        .await;

        let AttemptOutcome::Failed {
            doom_loop_signals, ..
        } = outcome
        else {
            panic!("length completion must fail");
        };
        assert_eq!(MAX_COLLECTED_DOOM_LOOP_SIGNALS, doom_loop_signals.len());
        assert!(
            doom_loop_signals
                .iter()
                .all(|label| label.len() <= MAX_DOOM_LOOP_SIGNAL_BYTES)
        );
        let SamplingEvent::DoomLoopSignals { triggers, .. } =
            event_rx.try_recv().expect("bounded signal event")
        else {
            panic!("expected detector signal event");
        };
        assert_eq!(doom_loop_signals, triggers);
    }

    #[tokio::test]
    async fn length_policy_fail_converts_completed_to_failed() {
        let outcome = drive_length_event(
            length_completed_event("partial"),
            fuigo_sampling_types::LengthPolicy::Fail,
        )
        .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed {
                error: SamplingError::MaxTokensTruncation,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn length_policy_salvage_completes_with_partial_content() {
        let outcome = drive_length_event(
            length_completed_event("partial"),
            fuigo_sampling_types::LengthPolicy::CompletePartial,
        )
        .await;
        let AttemptOutcome::Completed { response, .. } = outcome else {
            panic!("expected completed partial response");
        };
        assert_eq!(response.assistant_text(), "partial");
        assert_eq!(
            response.stop_reason,
            Some(fuigo_sampling_types::StopReason::Length)
        );
    }

    fn with_tool_call(mut event: SamplingEvent, arguments: &str) -> SamplingEvent {
        let SamplingEvent::Completed { response, .. } = &mut event else {
            unreachable!("helper builds Completed");
        };
        let Some(fuigo_sampling_types::ConversationItem::Assistant(a)) = response.items.last_mut()
        else {
            unreachable!("helper builds a trailing Assistant item");
        };
        a.tool_calls = vec![fuigo_sampling_types::ToolCall {
            id: "call_1".into(),
            name: "do_thing".into(),
            arguments: arguments.into(),
        }];
        event
    }

    /// Default policy: Length with tool calls is delivered with the Length stop reason, which tells the turn loop not to run the last call.
    #[tokio::test]
    async fn length_policy_default_completes_with_tool_calls() {
        for arguments in ["{\"x\": 1}", "{\"x\": \"trunc"] {
            let event = with_tool_call(length_completed_event("partial"), arguments);
            let outcome =
                drive_length_event(event, fuigo_sampling_types::LengthPolicy::default()).await;
            match outcome {
                AttemptOutcome::Completed { response, .. } => {
                    assert_eq!(response.tool_calls().len(), 1);
                    assert_eq!(response.tool_calls()[0].arguments.as_ref(), arguments);
                    assert_eq!(
                        response.stop_reason,
                        Some(fuigo_sampling_types::StopReason::Length)
                    );
                }
                other => panic!("expected Completed, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn length_policy_salvage_empty_still_fails() {
        let outcome = drive_length_event(
            length_completed_event(""),
            fuigo_sampling_types::LengthPolicy::CompletePartial,
        )
        .await;
        assert!(matches!(
            outcome,
            AttemptOutcome::Failed {
                error: SamplingError::MaxTokensTruncation,
                ..
            }
        ));
    }

    #[test]
    fn synthesize_idle_timeout_extracts_elapsed_secs() {
        let info = SamplingErrorInfo {
            kind: SamplingErrorKind::IdleTimeout,
            status_code: None,
            message: "inference idle timeout after 240s with no chunks".to_string(),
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
            credential: SentCredential::Unknown,
        };
        let err = synthesize_from_info(&info);
        match err {
            SamplingError::IdleTimeout { elapsed_secs } => assert_eq!(elapsed_secs, 240),
            other => panic!("expected IdleTimeout, got {other:?}"),
        }
    }

    #[test]
    fn synthesize_api_500_round_trips() {
        let info = SamplingErrorInfo {
            kind: SamplingErrorKind::Api,
            status_code: Some(500),
            message: "boom".to_string(),
            is_retryable: true,
            retry_after_secs: None,
            should_retry: Some(false),
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: SentCredential::Unknown,
        };
        let err = synthesize_from_info(&info);
        match err {
            SamplingError::Api {
                status,
                message,
                should_retry,
                ..
            } => {
                assert_eq!(status.as_u16(), 500);
                assert_eq!(message, "boom");
                assert_eq!(should_retry, Some(false), "server veto must survive");
            }
            other => panic!("expected Api, got {other:?}"),
        }
    }

    /// A coded invalid-image error must survive the info round trip.
    /// The message alone would not classify, so losing the code would silently disable strip recovery on synthesized failures.
    #[test]
    fn synthesize_preserves_error_code_and_image_classification() {
        let original = SamplingError::Api {
            status: reqwest::StatusCode::BAD_REQUEST,
            message: "some future wording without the legacy phrase".to_string(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: Some(ApiErrorCode::InvalidImage),
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        };
        assert!(original.is_image_processing_error());

        let info = SamplingErrorInfo::from(&original);
        assert_eq!(info.error_code, Some(ApiErrorCode::InvalidImage));

        let round_tripped = synthesize_from_info(&info);
        assert!(
            round_tripped.is_image_processing_error(),
            "round-tripped error must still classify: {round_tripped:?}"
        );
    }

    /// A StreamError-sourced info has `status_code: None`; synthesis falls back to a 500 Api error.
    /// That fallback must stay inside the classifier's 400|500 gate.
    /// Otherwise coded mid-stream image rejections silently stop stripping after the round trip.
    #[test]
    fn synthesize_stream_sourced_info_still_classifies_for_strip() {
        let original = SamplingError::StreamError {
            upstream: Default::default(),
            error_type: "invalid_request_error".into(),
            message: "bad image".into(),
            code: Some(ApiErrorCode::InvalidImage),
        };
        assert!(original.is_image_processing_error());

        let info = SamplingErrorInfo::from(&original);
        assert_eq!(info.status_code, None, "stream errors carry no status");

        let round_tripped = synthesize_from_info(&info);
        assert!(
            round_tripped.is_image_processing_error(),
            "stream-sourced round trip must still classify: {round_tripped:?}"
        );
    }

    #[test]
    fn synthesize_rate_limited_preserves_retry_after() {
        let info = SamplingErrorInfo {
            kind: SamplingErrorKind::RateLimited,
            status_code: Some(429),
            message: "slow down".to_string(),
            is_retryable: true,
            retry_after_secs: Some(7),
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
            model_metadata: None,
            empty_response_context: None,
            doom_loop_triggers: None,
            doom_loop_aborted_at_chunk: None,
            credential: SentCredential::Unknown,
        };
        let err = synthesize_from_info(&info);
        match err {
            SamplingError::Api {
                status,
                retry_after_secs,
                ..
            } => {
                assert_eq!(status.as_u16(), 429);
                assert_eq!(retry_after_secs, Some(7));
            }
            other => panic!("expected Api(429), got {other:?}"),
        }
    }

    #[test]
    fn synthesize_serialization_stays_serialization() {
        // Round-trip a REAL error's Display so a Display-template rewording cannot silently reintroduce double-prefixing
        let original = SamplingError::Serialization(
            serde_json::from_str::<i32>("missing field `delta`").unwrap_err(),
        );
        let info = SamplingErrorInfo::from(&original);
        let err = synthesize_from_info(&info);
        assert!(
            matches!(err, SamplingError::Serialization(_)),
            "expected Serialization, got {err:?}"
        );
        assert!(!err.is_retryable());
        assert_eq!(
            err.to_string(),
            info.message,
            "rebuilt Display must round-trip without double-prefixing"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retry_sleep_returns_immediately_on_cancellation() {
        let cancel_token = CancellationToken::new();
        let sleeper = sleep_or_cancel(Duration::from_secs(120), &cancel_token);
        tokio::pin!(sleeper);

        cancel_token.cancel();
        assert!(!sleeper.await);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_decision_cancellation_emits_terminal_cancel() {
        assert_retry_cancelled(SamplingError::EventStreamError("retry me".into()), None).await;
    }

    #[tokio::test(start_paused = true)]
    async fn overload_can_be_cancelled_after_the_normal_backoff_cap() {
        let mut error = overloaded_503();
        if let SamplingError::Api {
            retry_after_secs, ..
        } = &mut error
        {
            *retry_after_secs = Some(60);
        }
        assert_retry_cancelled(error, Some(Duration::from_secs(45))).await;
    }

    async fn assert_retry_cancelled(error: SamplingError, cancel_after: Option<Duration>) {
        let cancel_token = CancellationToken::new();
        if cancel_after.is_none() {
            cancel_token.cancel();
        }
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_tx = AccountingEvents::new(event_tx);
        let (completion_tx, completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_counts = RetryCounts::default();
        let mut request = ConversationRequest::default();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "test-model".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        let policy = RetryPolicy::default();
        let id = RequestId::from("cancel-backoff");
        let retry = apply_retry_decision(
            &error,
            &mut retry_counts,
            2,
            &policy,
            &event_tx,
            &id,
            &mut request,
            &mut client,
            &config,
            &cancel_token,
            &mut completion,
        );
        tokio::pin!(retry);
        if let Some(after) = cancel_after {
            assert!(tokio::time::timeout(after, &mut retry).await.is_err());
            cancel_token.cancel();
        }
        let cancelled = tokio::time::Instant::now();
        assert!(!retry.await);
        assert_eq!(cancelled.elapsed(), Duration::ZERO);
        assert!(matches!(
            event_rx.recv().await,
            Some(SamplingEvent::Retrying { .. })
        ));
        assert!(matches!(
            event_rx.recv().await,
            Some(SamplingEvent::AttemptAccounting { .. })
        ));
        assert!(matches!(
            event_rx.recv().await,
            Some(SamplingEvent::Failed { .. })
        ));
        assert!(
            completion_rx
                .await
                .expect("completion sent")
                .result
                .is_err()
        );
    }

    #[tokio::test]
    async fn tee_captures_first_error_only() {
        let items: Vec<SamplingResult<u32>> = vec![
            Ok(1),
            Err(SamplingError::EventStreamError("first".into())),
            Err(SamplingError::EventStreamError("second".into())),
        ];
        let raw = stream::iter(items).boxed();
        let (mut teed, cell) = tee_errors(raw);
        while teed.next().await.is_some() {}
        let captured = cell.lock().unwrap().take().expect("error captured");
        match captured {
            SamplingError::EventStreamError(msg) => assert_eq!(msg, "first"),
            other => panic!("expected EventStreamError, got {other:?}"),
        }
    }

    #[test]
    fn distinct_attempt_accounting_saturating_adds_known_values() {
        let mut usage = Some(TokenUsage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            ..Default::default()
        });
        merge_attempt_usage(
            &mut usage,
            Some(TokenUsage {
                prompt_tokens: 20,
                completion_tokens: 7,
                total_tokens: 27,
                reasoning_tokens: 2,
                ..Default::default()
            }),
        );

        let usage = usage.expect("known usage retained");
        assert_eq!(usage.prompt_tokens, 30);
        assert_eq!(usage.completion_tokens, 12);
        assert_eq!(usage.total_tokens, 42);
        assert_eq!(usage.reasoning_tokens, 2);
        assert_eq!(sum_cost_ticks(Some(100), Some(200)), Some(300));
        assert_eq!(sum_cost_ticks(Some(100), None), Some(100));
    }

    fn empty_response_err(reason: fuigo_sampling_types::EmptyReason) -> SamplingError {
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
                model: "test-model".into(),
                first_choice_seen: true,
                attempts: None,
            },
        }
    }

    fn overloaded_503() -> SamplingError {
        SamplingError::Api {
            status: reqwest::StatusCode::SERVICE_UNAVAILABLE,
            message: "overloaded".into(),
            model_metadata: None,
            retry_after_secs: None,
            should_retry: None,
            error_code: None,
            upstream_state: None,
            upstream_type: None,
            upstream_details: Default::default(),
        }
    }

    struct Ladder {
        /// `(attempt, max_retries, kind)` of every `Retrying` event, in order.
        retrying: Vec<(u32, u32, String)>,
        /// Virtual time slept across all backoffs.
        slept: Duration,
        /// Provider calls: the original attempt plus every resend the decisions allowed.
        calls: usize,
        failed_kind: Option<String>,
        /// `empty_response_context.attempts` of the terminal `Failed` event, when it carried one.
        failed_empty_attempts: Option<u32>,
    }

    /// Drive `apply_retry_decision` the way the request loop does: attempt `n` (0-based) fails with `error_for(n)`, and each "continue" makes one more attempt.
    async fn retry_ladder(error_for: impl Fn(usize) -> SamplingError, max_retries: u32) -> Ladder {
        let cancel_token = CancellationToken::new();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let event_tx = AccountingEvents::new(event_tx);
        let (completion_tx, _completion_rx) = oneshot::channel();
        let mut completion = CompletionState::new(Some(completion_tx));
        let mut retry_counts = RetryCounts::default();
        let mut request = ConversationRequest::default();
        let config = SamplerConfig {
            base_url: "http://localhost".into(),
            model: "test-model".into(),
            ..Default::default()
        };
        let mut client = SamplingClient::new(config.clone()).expect("test client");
        let started = tokio::time::Instant::now();
        let mut calls = 0;
        loop {
            assert!(calls < 50, "the retry ladder never terminated");
            let err = error_for(calls);
            calls += 1;
            let keep_going = apply_retry_decision(
                &err,
                &mut retry_counts,
                max_retries,
                &RetryPolicy::default(),
                &event_tx,
                &RequestId::from("ladder"),
                &mut request,
                &mut client,
                &config,
                &cancel_token,
                &mut completion,
            )
            .await;
            if !keep_going {
                break;
            }
        }
        let slept = started.elapsed();
        let mut ladder = Ladder {
            retrying: Vec::new(),
            slept,
            calls,
            failed_kind: None,
            failed_empty_attempts: None,
        };
        while let Ok(event) = event_rx.try_recv() {
            match event {
                SamplingEvent::Retrying {
                    attempt,
                    max_retries,
                    kind,
                    ..
                } => ladder
                    .retrying
                    .push((attempt, max_retries, kind.as_str().to_string())),
                SamplingEvent::Failed { error, .. } => {
                    ladder.failed_kind = Some(error.kind.as_str().to_string());
                    ladder.failed_empty_attempts = error
                        .empty_response_context
                        .as_ref()
                        .and_then(|context| context.attempts);
                }
                _ => {}
            }
        }
        ladder
    }

    fn retrying(attempt: u32, max_retries: u32, kind: &str) -> (u32, u32, String) {
        (attempt, max_retries, kind.to_string())
    }

    /// An exhausted empty-response budget tells the shell how many attempts it spent, so the
    /// turn's terminal reaches the client as an exhaustion that names them ("failed after 3
    /// attempts") instead of a bare failure that never mentions the cap the user watched climb.
    #[tokio::test(start_paused = true)]
    async fn an_exhausted_empty_response_budget_reports_the_attempts_it_spent() {
        use fuigo_sampling_types::EmptyReason::{NoVisibleContent, ReasoningOnly};
        // The customer's shape: reasoning-only, then cached fully-empty replies on one budget.
        let ladder = retry_ladder(
            |n| {
                empty_response_err(if n == 0 {
                    ReasoningOnly
                } else {
                    NoVisibleContent
                })
            },
            retry_mod::DEFAULT_MAX_RETRIES,
        )
        .await;
        assert_eq!(ladder.calls, 3, "the original reply plus its two resends");
        assert_eq!(ladder.failed_kind.as_deref(), Some("empty_response"));
        assert_eq!(
            ladder.failed_empty_attempts,
            Some(3),
            "the attempts the shared empty-response budget spent"
        );

        // A configured budget that funds no resend at all still reports its single attempt.
        let unfunded = retry_ladder(|_| empty_response_err(NoVisibleContent), 1).await;
        assert_eq!(unfunded.calls, 1);
        assert_eq!(unfunded.failed_empty_attempts, Some(1));
        // Think-only resends have their own budget; only a configured 0 (resends off) turns them off.
        let think_only_off = retry_ladder(|_| empty_response_err(ReasoningOnly), 0).await;
        assert_eq!(think_only_off.calls, 1);
        assert_eq!(think_only_off.failed_empty_attempts, Some(1));
    }

    /// A 503 retry must not spend the empty-response budget: it counts empty replies only.
    /// The ladder runs on Chat Completions (the default backend), so a think-only reply has its five resends.
    #[tokio::test(start_paused = true)]
    async fn empty_replies_after_a_503_keep_their_own_budget() {
        use fuigo_sampling_types::EmptyReason::ReasoningOnly;
        let ladder = retry_ladder(
            |n| match n {
                0 => overloaded_503(),
                _ => empty_response_err(ReasoningOnly),
            },
            retry_mod::DEFAULT_MAX_RETRIES,
        )
        .await;
        assert_eq!(
            ladder.retrying,
            vec![
                retrying(1, 15, "api"),
                retrying(1, 6, "empty_response"),
                retrying(2, 6, "empty_response"),
                retrying(3, 6, "empty_response"),
                retrying(4, 6, "empty_response"),
                retrying(5, 6, "empty_response")
            ],
            "the 503 retry, then all five think-only resends announced against their own budget"
        );
        assert_eq!(
            ladder.calls, 7,
            "503, the empty reply, and its five resends"
        );
        assert_eq!(ladder.failed_kind.as_deref(), Some("empty_response"));
        assert_eq!(ladder.failed_empty_attempts, Some(6));
        assert!(
            ladder.slept >= Duration::from_millis(11_600)
                && ladder.slept <= Duration::from_millis(12_400),
            "the 503's ~2 s (+/-20%) plus five fixed 2 s waits: {:?}",
            ladder.slept
        );
    }

    /// Fully empty replies keep their two resends even when other retries happen in between.
    #[tokio::test(start_paused = true)]
    async fn fully_empty_resends_are_counted_on_their_own_across_other_retries() {
        use fuigo_sampling_types::EmptyReason::NoVisibleContent;
        let ladder = retry_ladder(
            |n| match n {
                0 | 2 => empty_response_err(NoVisibleContent),
                _ => overloaded_503(),
            },
            5,
        )
        .await;
        assert_eq!(
            ladder.retrying,
            vec![
                retrying(1, 3, "empty_response"),
                retrying(2, 5, "api"),
                retrying(2, 3, "empty_response"),
                retrying(4, 5, "api"),
            ],
            "empty resends count 1, 2 of their cap; 503 attempts keep counting against the configured budget"
        );
        assert_eq!(
            ladder.calls, 5,
            "the configured budget still bounds the request"
        );
        assert_eq!(ladder.failed_kind.as_deref(), Some("api"));
        assert!(
            ladder.slept >= Duration::from_millis(20_000)
                && ladder.slept <= Duration::from_millis(28_000),
            "2 s + ~4 s + 2 s + ~16 s (+/-20% on the ladder): {:?}",
            ladder.slept
        );
    }

    /// A think-only resend has its own budget and never raises the budget of what follows: a 503 after it runs out on the configured budget.
    #[tokio::test(start_paused = true)]
    async fn a_503_after_a_reasoning_only_resend_stays_on_the_configured_budget() {
        use fuigo_sampling_types::EmptyReason::ReasoningOnly;
        let ladder = retry_ladder(
            |n| match n {
                0 => empty_response_err(ReasoningOnly),
                _ => overloaded_503(),
            },
            4,
        )
        .await;
        assert_eq!(
            ladder.retrying,
            vec![
                retrying(1, 6, "empty_response"),
                retrying(2, 4, "api"),
                retrying(3, 4, "api"),
            ],
            "the think-only resend is announced against its own 6, and the 503s keep counting against the configured 4"
        );
        assert_eq!(
            ladder.calls, 4,
            "four attempts in all, the configured budget"
        );
        assert_eq!(ladder.failed_kind.as_deref(), Some("api"));
        assert!(
            ladder.slept >= Duration::from_millis(11_600)
                && ladder.slept <= Duration::from_millis(16_400),
            "2 s + ~4 s + ~8 s (+/-20% on the ladder): {:?}",
            ladder.slept
        );
    }

    /// P189 A2 (step 4): for a call that is not cancelled `init_or_cancel` is the identity on the init result
    /// (value and error mapping), and holds no state; only a cancelled token changes the outcome.
    #[tokio::test]
    async fn init_or_cancel_is_transparent_for_a_call_that_is_not_cancelled() {
        let token = CancellationToken::new();
        let ok = init_or_cancel(async { Ok::<_, SamplingError>(7_u32) }, &token).await;
        assert!(matches!(ok, Ok(7)));
        let failed = init_or_cancel(
            async { Err::<u32, _>(SamplingError::InvalidConfiguration("x")) },
            &token,
        )
        .await;
        assert!(matches!(failed, Err(AttemptOutcome::InitFailed { .. })));
        assert!(!token.is_cancelled());
        token.cancel();
        let cancelled = init_or_cancel(std::future::pending::<SamplingResult<u32>>(), &token).await;
        assert!(matches!(cancelled, Err(AttemptOutcome::Cancelled)));
    }
}

#[cfg(test)]
mod boundary_refusal_tests {
    use super::*;

    #[test]
    fn r1_actor_reconstruction_retains_raw_envelope_decision() {
        let error = fuigo_sampling_types::error::try_parse_stream_error_for_request(
            r#"{"error":{"message":"busy","provider_specific_fields":{"message":"API key has been revoked"}}}"#, true,
        ).unwrap();
        let info = SamplingErrorInfo::from(&error);
        let replay: SamplingErrorInfo =
            serde_json::from_value(serde_json::to_value(info).unwrap()).unwrap();
        let reconstructed = synthesize_from_info(&replay);
        reconstructed.assert_boundary_classified();
        assert_eq!(
            reconstructed.upstream().classification(),
            error.upstream().classification()
        );
        assert!(reconstructed.is_terminal_refusal());
        assert!(!reconstructed.is_retryable());
    }
    #[test]
    fn r2_auth_mirror_preserves_status_without_legacy_projection() {
        let original = SamplingError::Auth {
            message: "unauthorized".into(),
            credential: SentCredential::Sent,
            status: 401,
            upstream: fuigo_sampling_types::error::UpstreamError {
                flux_routed: true,
                ..Default::default()
            }
            .with_body(401, b"{}"),
        };
        let info = SamplingErrorInfo::from(&original);
        // 413f407d6 events.rs:331: HTTP status never occupied Auth's legacy slot.
        assert_eq!(info.status_code, None);
        let replay: SamplingErrorInfo =
            serde_json::from_value(serde_json::to_value(info).unwrap()).unwrap();
        let reconstructed = synthesize_from_info(&replay);
        assert!(matches!(
            reconstructed,
            SamplingError::Auth { status: 401, .. }
        ));
        assert_eq!(reconstructed.upstream(), original.upstream());
    }

    /// Past the shared empty-response cap a think-only reply is resent only for a clean attempt, and only inside the
    /// window from the first think-only reply; once the window is spent the turn ends without the remaining attempts.
    #[tokio::test(start_paused = true)]
    async fn think_only_extra_resends_need_a_clean_attempt_inside_the_window() {
        let first = tokio::time::Instant::now();
        // Inside the shared cap nothing changes, whatever was streamed and however long it took.
        assert!(think_only_resend_allowed(
            0,
            true,
            Duration::from_secs(3_600)
        ));
        assert!(think_only_resend_allowed(
            1,
            true,
            Duration::from_secs(3_600)
        ));
        tokio::time::advance(retry_mod::THINK_ONLY_EXTRA_RESEND_WINDOW - Duration::from_secs(1))
            .await;
        assert!(think_only_resend_allowed(2, false, first.elapsed()));
        assert!(think_only_resend_allowed(4, false, first.elapsed()));
        assert!(
            !think_only_resend_allowed(2, true, first.elapsed()),
            "an attempt that streamed text or a tool-call fragment is never resent under this budget"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            !think_only_resend_allowed(2, false, first.elapsed()),
            "the window is spent"
        );
        assert_eq!(
            retry_mod::THINK_ONLY_EXTRA_RESEND_WINDOW,
            Duration::from_secs(180)
        );
    }
}
