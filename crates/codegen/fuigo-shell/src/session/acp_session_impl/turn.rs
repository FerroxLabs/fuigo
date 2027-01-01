//! Turn execution for `SessionActor`: `handle_prompt`, the sampling loop, and turn-end handling.
use super::*;
use crate::session::InputAuthority;
use crate::util::dual_clock::DualClock;
use fuigo_sampler::retry::StepSends;
use fuigo_sampling_types::OutputRetries;
use fuigo_tools::implementations::fuigo_build::LoopFireMode;
use fuigo_tools::implementations::fuigo_build::task::types::{
    SubagentEvent, SubagentMarkUsageNotAppliedRequest, SubagentWaitPromptDrainedRequest,
};
use fuigo_tools::types::tool::ToolKind;
use tracing::Instrument;
/// Synthetic tool the model calls to return its schema-constrained final answer on backends that can't constrain output natively (Messages API).
/// The loop intercepts it; it never executes as a real tool.
const STRUCTURED_OUTPUT_TOOL: &str = "StructuredOutput";
/// Max times the model may re-call `StructuredOutput` with non-conforming args before the turn ends with the last validation error.
const STRUCTURED_OUTPUT_MAX_RETRIES: u32 = 3;
/// Turn-freeze usage drain: bounds a wedged foreground child at turn end;
/// folds normally land in one or two polls because they run before worktree
/// dispose. The child completion path's bounded parent awaits are sized to
/// fit inside this (compile-time asserted at `PARENT_ACK_TIMEOUT`).
pub(crate) const SUBAGENT_USAGE_DRAIN: std::time::Duration = std::time::Duration::from_secs(120);
#[derive(Default)]
struct ModelStep {
    output: Arc<OutputRetries>,
    first_send_at: Option<tokio::time::Instant>,
    send_cap: Option<u32>,
}

impl ModelStep {
    fn next(&mut self) {
        StepSends::next_step();
        self.output = Arc::default();
        self.first_send_at = None;
    }

    fn can_recover(&self) -> bool {
        StepSends::can_resend(&self.output)
            && self.send_cap.is_none_or(|cap| self.output.sends() < cap)
    }
}

/// What a `StructuredOutput` tool call means for the turn (see
/// `handle_structured_output_tool_call`).
enum StructuredOutputStep {
    /// Accepted, or retries exhausted: the carried result is the final output.
    Complete(Result<serde_json::Value, String>),
    /// Non-conforming args; a corrective tool_result was pushed, so re-sample.
    Retry,
    /// No sole StructuredOutput call (absent, or co-emitted with real tools that should run this round).
    Proceed,
}
/// Parse `raw` as JSON and validate it against a `validator` compiled once per turn.
/// Returns the value on success, or a human-readable error (shown to the model on retry and to the client as `structuredOutputError`).
/// A `validator` of `Err` means the user's schema itself was invalid.
fn validate_structured_output(
    validator: &Result<jsonschema::Validator, String>,
    raw: &str,
) -> Result<serde_json::Value, String> {
    let validator = validator.as_ref().map_err(Clone::clone)?;
    let value: serde_json::Value = serde_json::from_str(raw.trim())
        .map_err(|e| format!("model output was not valid JSON: {e}"))?;
    match validator.validate(&value) {
        Ok(()) => Ok(value),
        Err(e) => Err(format!("output does not match the required schema: {e}")),
    }
}
/// Closes a prompt's hook mark on every way out of it.
struct HookTurn<'a>(&'a SessionActor);

impl Drop for HookTurn<'_> {
    fn drop(&mut self) {
        // The actor's tasks share one thread, so the lock is free here; if not, the next prompt's start clears it.
        if let Ok(mut s) = self.0.file_state_tracker.shell_snapshots().try_lock() {
            s.turn_open = false;
            s.hook_ran_in_turn = false;
        }
    }
}

/// Result of the turn-end usage drain (and cancel's no-drain snapshot).
///
/// Only [`Self::fail_closed`] marks the ledgers.
/// Sticky and background live are **report-level only** (tokens still land on the session ledger).
pub(super) struct UsageDrainOutcome {
    /// Query failure, or a foreground child still live after timeout/cancel.
    /// Marks both the prompt and session bills incomplete.
    /// (True apply-miss stains ledgers at fold time via `mark_apply_miss_incomplete`, not here.)
    pub(super) fail_closed: bool,
    /// A background child is still running: only this prompt's report is incomplete; its spend reaches the session ledger at completion.
    pub(super) background_live: bool,
    /// Pin-scoped sticky (session-only attribution or apply-miss report).
    /// Marks the report incomplete only; it does not stain ledgers by itself.
    pub(super) sticky_report: bool,
}
impl UsageDrainOutcome {
    /// Wire / attach incomplete: fail-closed, background, or sticky.
    pub(super) fn report_incomplete(&self) -> bool {
        self.fail_closed || self.background_live || self.sticky_report
    }
    /// Map an outstanding reply without a multi-second drain (cancel path).
    /// Same policy as freeze's terminal outcome: a live foreground child is fail-closed; sticky and background are report-only.
    pub(super) fn from_outstanding_reply(
        reply: Option<
            &fuigo_tools::implementations::fuigo_build::task::types::SubagentOutstandingReply,
        >,
    ) -> Self {
        match reply {
            None => Self {
                fail_closed: true,
                background_live: false,
                sticky_report: false,
            },
            Some(r) => Self {
                fail_closed: !r.live_ids.is_empty(),
                background_live: r.background_live,
                sticky_report: r.subagent_usage_not_applied,
            },
        }
    }
}
/// Accumulates a turn's per-call token usage and tool-call presence across the agentic loop's model calls, recording running totals on the turn span.
/// Kept out of the loop body so telemetry bookkeeping doesn't obscure control flow.
#[derive(Default)]
struct TurnSpanTotals {
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    has_tool_call: bool,
}
impl TurnSpanTotals {
    /// Fold one model response into the totals and update the span.
    /// Tokens sum (each call is billed its full prompt); has_tool_call ORs (the final call has none).
    /// `stop_reason` is last-wins (the terminal reason), not summed.
    fn record(&mut self, span: &tracing::Span, response: &ConversationResponse) {
        if let Some(u) = response.usage.as_ref() {
            self.input_tokens += i64::from(u.prompt_tokens);
            self.output_tokens += i64::from(u.completion_tokens);
            self.cache_read_tokens += i64::from(u.cached_prompt_tokens);
            span.record("input_tokens", self.input_tokens);
            span.record("output_tokens", self.output_tokens);
            span.record("cache_read_tokens", self.cache_read_tokens);
        }
        if let Some(sr) = response.stop_reason {
            span.record("stop_reason", sr.as_str());
        }
        self.has_tool_call |= !response.tool_calls().is_empty();
        span.record("response.has_tool_call", self.has_tool_call);
        record_last_sample(
            span,
            response
                .stop_reason
                .map_or(LAST_SAMPLE_STOP_REASON_UNREPORTED, |sr| sr.as_str()),
            !response.tool_calls().is_empty(),
            response
                .usage
                .as_ref()
                .map_or(0, |u| i64::from(u.completion_tokens)),
        );
    }
}
/// Single writer for the `last_sample.*` fields, shared by the delivered and failed paths so the field set cannot drift between them.
fn record_last_sample(
    span: &tracing::Span,
    stop_reason: &str,
    has_tool_call: bool,
    output_tokens: i64,
) {
    debug_assert!(
        span.is_disabled() || span.has_field("last_sample.stop_reason"),
        "current span does not declare last_sample.* fields"
    );
    span.record("last_sample.stop_reason", stop_reason);
    span.record("last_sample.has_tool_call", has_tool_call);
    span.record("last_sample.output_tokens", output_tokens);
}
/// Recorded when a response reports no stop reason, so no stale previous-sample value survives.
const LAST_SAMPLE_STOP_REASON_UNREPORTED: &str = "unreported";
/// `last_sample.stop_reason` for a failed call with no reported stop reason.
const LAST_SAMPLE_STOP_REASON_ERROR: &str = "error";
/// Record `last_sample.*` for a failed call `TurnSpanTotals::record` never sees; otherwise the span keeps describing the previous sample.
/// A resubmit's next response overwrites these fields.
pub(super) fn record_failed_sample_on_turn_span(
    span: &tracing::Span,
    kind: fuigo_sampler::SamplingErrorKind,
) {
    let stop_reason = match kind {
        fuigo_sampler::SamplingErrorKind::MaxTokensTruncation => {
            fuigo_sampling_types::StopReason::Length.as_str()
        }
        _ => LAST_SAMPLE_STOP_REASON_ERROR,
    };
    record_last_sample(span, stop_reason, false, 0);
}
/// How the turn's per-block user-message echo is published to clients / `updates.jsonl`.
///
/// Rewind / fork truncation (`replay_to_prompt`, `truncate_for_prompt_by`) recovers turn boundaries by counting persisted `UserMessageChunk` runs.
/// Every turn consumes a `prompt_index`, so every mode persists the echo.
/// Turns whose content must not render as a user prompt (notification drain) are hidden by the *pager* via the `hideFromScrollback` chunk meta.
/// The persisted line is never omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserEchoMode {
    /// Broadcast live and persist (real user / cron / skill turns).
    Broadcast,
    /// Persist without live broadcast.
    /// Interject-fallback: panes already rendered the text, so a live echo would duplicate it.
    /// Notification drain: model-only content (the UI shows it via side channels: monitor gutter, task pane) that no pane should render live.
    PersistOnly,
}
/// P89. How a turn ended, for the execution's terminal receipt: whether the turn was only
/// interrupted (so an active goal's next turn may reopen the record) or a limit stopped it.
///
/// A limit is a budget denial, `--max-turns`, or anything the bounded-execution layer itself ended
/// the turn with (`execution_incomplete`); the record's own counters are checked again when the
/// receipt is issued, so a cause misread here can never reopen a spent budget.
pub(super) fn turn_end_of(
    result: &Result<TurnOutcome, acp::Error>,
) -> crate::session::execution_state::TurnEnd {
    use crate::session::execution_state::TurnEnd;
    match result {
        Ok(TurnOutcome::Completed {
            stop: CompletedStop::EndTurn,
            ..
        }) => TurnEnd::Succeeded,
        Ok(TurnOutcome::Completed { .. })
        | Ok(TurnOutcome::Cancelled { .. })
        | Ok(TurnOutcome::StationarityEnded { .. }) => TurnEnd::Interrupted,
        Ok(TurnOutcome::MaxTurnsReached { .. }) => TurnEnd::Stopped,
        Err(err) => turn_end_of_error(err),
    }
}

/// P144. Whether the process runtime limit (`FUIGO_MAX_RUNTIME_SECS`) has passed.
fn runtime_limit_passed() -> bool {
    fuigo_sampler::execution_budget::process_budget()
        .ok()
        .flatten()
        .is_some_and(|budget| budget.expired())
}

/// P144. Whether the runtime limit has passed: the process deadline (`process_expired`), or the
/// execution has no time left (`execution_remaining`: the earlier of its durable deadline and an
/// inherited parent's, the bound the transport clamps each request to).
fn deadline_passed(
    process_expired: bool,
    execution_remaining: Option<std::time::Duration>,
) -> bool {
    process_expired || execution_remaining.is_some_and(|remaining| remaining.is_zero())
}

/// P144. A failure the provider answered with its own cause: any model-request failure except the
/// ones that mean no answer came (`http`: the transport gave up, its timeout ends at the deadline;
/// `idle_timeout`; `cancelled`) and the deadline's own refusals ("execution deadline exhausted ..."
/// before transport or during subscription authentication, status-less `api`). A provider answer can
/// arrive with or without a status (a server-sent stream error, an encrypted-content 400, a workflow
/// child's error), so a status is not required. The runtime limit did not end that request, so it
/// keeps its cause even when the deadline passed while it was being reported.
fn provider_answered(err: &acp::Error) -> bool {
    use fuigo_sampler::SamplingErrorKind as K;
    let data = err.data.as_ref();
    let text = |key: &str| {
        data.and_then(|data| data.get(key))
            .and_then(serde_json::Value::as_str)
    };
    if err.code == acp::Error::auth_required().code
        || data.is_some_and(|data| data.get("http_status").is_some())
    {
        return true;
    }
    let deadline_refusal = [text("message"), Some(err.message.as_str())]
        .into_iter()
        .flatten()
        .any(|message| message.contains("deadline exhausted"));
    match text("error_kind").and_then(|kind| kind.parse::<K>().ok()) {
        Some(K::Http | K::IdleTimeout | K::Cancelled) | None => false,
        Some(_) => !deadline_refusal,
    }
}

/// P144. Whether a turn that ended with `result` is reported as the runtime limit's denial: the
/// deadline has passed, and the turn was cancelled or failed for a reason that is not already a typed
/// budget denial or an execution receipt.
fn ends_at_runtime_limit(deadline_passed: bool, result: &Result<TurnOutcome, acp::Error>) -> bool {
    deadline_passed
        && match result {
            Ok(TurnOutcome::Cancelled { .. }) => true,
            Err(err) => {
                !crate::acp_error::ExecutionBudgetDenial::is_budget_denial(err)
                    && !provider_answered(err)
                    && err
                        .data
                        .as_ref()
                        .and_then(|data| data.get("error_kind"))
                        .and_then(serde_json::Value::as_str)
                        != Some(crate::acp_error::ERROR_KIND_EXECUTION_INCOMPLETE)
            }
            _ => false,
        }
}

#[cfg(test)]
mod runtime_limit_end_tests {
    use super::{TurnOutcome, ends_at_runtime_limit};
    use crate::acp_error::{
        AcpErrorKind, ExecutionBudgetDenial, ExecutionBudgetRule, error_data_with_fields,
    };
    use agent_client_protocol as acp;

    #[test]
    fn a_cancelled_or_failed_turn_past_the_deadline_is_the_runtime_limit() {
        let cancelled = || {
            Ok(TurnOutcome::Cancelled {
                category: None,
                context: None,
            })
        };
        let failed = || Err(crate::acp_error::internal_error("request timed out"));
        assert!(ends_at_runtime_limit(true, &cancelled()));
        assert!(ends_at_runtime_limit(true, &failed()));
        assert!(
            !ends_at_runtime_limit(false, &cancelled()),
            "no deadline passed: a cancel stays a cancel"
        );
        assert!(
            !ends_at_runtime_limit(false, &failed()),
            "no deadline passed: a failure stays a failure"
        );
        assert!(
            !ends_at_runtime_limit(true, &Ok(TurnOutcome::MaxTurnsReached { limit: 1 })),
            "--max-turns keeps its stop"
        );
        let typed =
            ExecutionBudgetDenial::without_token_figures(ExecutionBudgetRule::ModelCallLimit)
                .to_acp_error();
        assert!(
            !ends_at_runtime_limit(true, &Err(typed)),
            "an existing denial keeps its rule"
        );
        let receipt = acp::Error::internal_error().data(error_data_with_fields(
            AcpErrorKind::ExecutionIncomplete,
            "receipt",
            serde_json::json!({ "partial": true }),
        ));
        assert!(
            !ends_at_runtime_limit(true, &Err(receipt)),
            "an execution receipt keeps its shape"
        );
    }

    /// P144. A failure the provider answered with its own cause (a status it sent, an
    /// authentication refusal, a rate limit) keeps that cause even when the deadline has passed by the
    /// time the turn returns: reporting it can take seconds (the failed-event drain), and the limit did
    /// not end that request. A transport failure with no answer (the request's timeout ends at the
    /// deadline) and the pre-transport deadline refusal are still the runtime limit.
    #[test]
    fn a_provider_answered_failure_keeps_its_cause_past_the_deadline() {
        use crate::sampling::error::terminal_error_data;
        use fuigo_sampler::SamplingErrorKind as K;
        let said = |message: &str, status: Option<u16>, kind: K| {
            Err(acp::Error::internal_error().data(terminal_error_data(
                message.into(),
                status,
                kind,
            )))
        };
        let err = |status: Option<u16>, kind: K| said("provider said no", status, kind);
        assert!(
            !ends_at_runtime_limit(true, &err(Some(500), K::Api)),
            "a status the provider sent"
        );
        assert!(
            !ends_at_runtime_limit(true, &err(None, K::Auth)),
            "an authentication refusal"
        );
        assert!(
            !ends_at_runtime_limit(true, &err(None, K::RateLimited)),
            "a rate limit"
        );
        let unauthorized =
            Err(acp::Error::auth_required().data(terminal_error_data("401".into(), None, K::Api)));
        assert!(
            !ends_at_runtime_limit(true, &unauthorized),
            "a 401 is an authentication refusal"
        );
        // A provider answer can arrive status-less (a server-sent stream error, an
        // encrypted-content 400, a workflow child's error); it is still the provider's own cause.
        assert!(
            !ends_at_runtime_limit(true, &err(None, K::Api)),
            "a status-less provider answer"
        );
        assert!(
            !ends_at_runtime_limit(true, &err(None, K::Serialization)),
            "an unreadable provider answer"
        );
        assert!(
            ends_at_runtime_limit(true, &err(None, K::Http)),
            "a transport failure with no answer"
        );
        assert!(
            ends_at_runtime_limit(true, &err(None, K::IdleTimeout)),
            "a stream that went silent"
        );
        assert!(
            ends_at_runtime_limit(true, &err(None, K::Cancelled)),
            "a request cut short"
        );
        for refusal in [
            "execution deadline exhausted before transport",
            "execution deadline exhausted during subscription authentication",
        ] {
            let pre_transport = Err(acp::Error::invalid_params().data(terminal_error_data(
                refusal.into(),
                None,
                K::Api,
            )));
            assert!(
                ends_at_runtime_limit(true, &pre_transport),
                "the deadline's own refusal: {refusal}"
            );
        }
    }

    /// P144. The deadline has passed when the process deadline has, or the execution has
    /// no time left (`remaining_time`: the earlier of its durable deadline and an inherited parent's,
    /// the same bound the transport clamps to).
    #[test]
    fn either_deadline_passing_is_the_runtime_limit() {
        use super::deadline_passed;
        use std::time::Duration;
        assert!(deadline_passed(true, None), "the process deadline");
        assert!(
            deadline_passed(false, Some(Duration::ZERO)),
            "the execution's own or inherited deadline"
        );
        assert!(
            !deadline_passed(false, Some(Duration::from_millis(1))),
            "time left"
        );
        assert!(!deadline_passed(false, None), "no deadline at all");
    }
}

/// [`turn_end_of`] for a turn that failed with `err`.
pub(super) fn turn_end_of_error(err: &acp::Error) -> crate::session::execution_state::TurnEnd {
    use crate::session::execution_state::TurnEnd;
    let bounded_execution = crate::acp_error::ExecutionBudgetDenial::is_budget_denial(err)
        || err
            .data
            .as_ref()
            .and_then(|data| data.get("error_kind"))
            .and_then(serde_json::Value::as_str)
            == Some(crate::acp_error::ERROR_KIND_EXECUTION_INCOMPLETE);
    if bounded_execution {
        TurnEnd::Stopped
    } else {
        TurnEnd::Interrupted
    }
}

fn user_echo_mode(prompt_id: &str, input_origin: &InputOrigin) -> UserEchoMode {
    if super::interjection::is_interject_fallback(prompt_id)
        || matches!(
            input_origin.as_prompt_origin(),
            PromptOrigin::NotificationDrain
        )
    {
        UserEchoMode::PersistOnly
    } else {
        UserEchoMode::Broadcast
    }
}
impl SessionActor {
    /// Exactly once per turn: the cancel path and the turn's own post-loop both announce.
    pub(super) async fn notify_turn_abort(
        &self,
        epoch: TurnEpoch,
        reason: fuigo_agent_lifecycle::TurnAbortReason,
    ) {
        if !self.turn_abort.try_mark_announced(epoch) {
            return;
        }
        let input = fuigo_agent_lifecycle::TurnAbortInput::new(reason);
        for contributor in self.extension_registry.turn_lifecycle_contributors() {
            contributor.on_turn_abort(&input).await;
        }
    }
    /// Run the image-normalization pipeline (re-encode caps, min-side and integrity checks) and return the surviving images.
    /// Compression, re-encode-fallback, and dropped notices are appended to `text_out` and mirrored as `ImageCompressed`/`ImageDropped`.
    /// Only text is appended; image data never enters a string.
    /// The session's permission manager for `@file` mentions and pasted images; a PreToolUse hook that may run on the
    /// real read_file call keeps their asks binding.
    /// Every name the read tool can go by is tested: `read_file`, its aliases (`hashline_read`) and the session's
    /// client-facing name after any rename (round-4 M3).
    async fn read_gate(&self) -> crate::session::prompt_parser::ReadGate<'_> {
        let renamed = self
            .tool_bridge_handle()
            .tool_for_kind(fuigo_tools::types::tool::ToolKind::Read)
            .await;
        let hooked = |name: &str| {
            self.has_enabled_hooks_matching(fuigo_hooks::event::HookEventName::PreToolUse, name)
        };
        let hook_may_ask = std::iter::once("read_file")
            .chain(fuigo_tools::types::fuigo_names_for("Read"))
            .any(hooked)
            || renamed.as_deref().is_some_and(hooked);
        crate::session::prompt_parser::ReadGate {
            handle: &self.permissions,
            hook_may_ask,
        }
    }

    /// Single owner of the notice/notify wiring, shared by the prompt path and the interjection drain.
    /// Images read from a file a Read rule denies or asks for are dropped first, with a notice, on every path.
    pub(crate) async fn normalize_images_with_notices(
        &self,
        text_out: &mut String,
        mut images: Vec<acp::ImageContent>,
        is_cursor: bool,
    ) -> (Vec<acp::ImageContent>, Vec<usize>) {
        let (notices, indices) = crate::session::prompt_parser::drop_read_restricted_images(
            &mut images,
            self.read_gate().await,
            self.tool_context.cwd.as_path(),
        )
        .await;
        for message in notices {
            self.send_fuigo_notification(FuigoSessionUpdate::ConfigNotice { message })
                .await;
        }
        let mut norm_result =
            crate::session::image_normalize::normalize_images(images, is_cursor).await;
        use crate::extensions::notification::ImageCompressedEntry;
        if !norm_result.compressed.is_empty() {
            text_out.push_str(&crate::session::image_normalize::render_compression_notice(
                &norm_result.compressed,
                is_cursor,
            ));
            let message = norm_result
                .compressed
                .iter()
                .map(|c| c.display())
                .collect::<Vec<_>>()
                .join("; ");
            let images = norm_result
                .compressed
                .iter()
                .map(ImageCompressedEntry::from)
                .collect();
            self.send_fuigo_notification(FuigoSessionUpdate::ImageCompressed { images, message })
                .await;
        }
        if !norm_result.re_encode_fallbacks.is_empty() {
            text_out.push_str(
                &crate::session::image_normalize::render_re_encode_fallback_notice(
                    &norm_result.re_encode_fallbacks,
                    is_cursor,
                ),
            );
            self.send_fuigo_notification(FuigoSessionUpdate::ImageCompressed {
                images: vec![],
                message: norm_result.re_encode_fallbacks.join(" "),
            })
            .await;
        }
        if let Some((notice, notes)) = crate::session::image_normalize::dropped_to_envelope(
            std::mem::take(&mut norm_result.dropped),
            is_cursor,
        ) {
            text_out.push_str(&notice);
            self.send_fuigo_notification(FuigoSessionUpdate::ImageDropped { notes })
                .await;
        }
        let indices = norm_result
            .image_indices
            .into_iter()
            .map(|index| indices[index])
            .collect();
        (norm_result.images, indices)
    }
    fn emit_prompt_echo(
        &self,
        live: Option<&acp::ContentBlock>,
        saved: Option<acp::ContentBlock>,
        meta: &Option<serde_json::Map<String, serde_json::Value>>,
        echo_mode: UserEchoMode,
    ) {
        let notification = |block, notification_meta| {
            let update = acp::SessionUpdate::UserMessageChunk(
                acp::ContentChunk::new(block).meta(meta.clone()),
            );
            acp::SessionNotification::new(self.session_info.id.clone(), update)
                .meta(notification_meta)
        };
        let mut notification_meta = self.build_notification_meta().as_object().cloned();
        if let Some(saved) = saved {
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::Update(
                    crate::session::storage::SessionUpdate::Acp(Box::new(notification(
                        saved,
                        notification_meta.clone(),
                    ))),
                ));
        } else if let Some(meta) = &mut notification_meta {
            // A reconnect cursor must point to a saved update.
            meta.remove("eventId");
        }
        if echo_mode == UserEchoMode::Broadcast
            && self.notifications.live_user_message_echo()
            && let Some(live) = live
        {
            self.emit_transient_notification(notification(live.clone(), notification_meta));
        }
    }

    pub(super) fn persist_host_turn_user_echo(&self, text: &str, origin: &InputOrigin) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let mut chunk_meta = serde_json::Map::new();
        chunk_meta.insert(
            crate::session::storage::HOST_TURN_META_KEY.into(),
            serde_json::json!(true),
        );
        if origin.as_prompt_origin().hide_user_echo_from_scrollback() {
            chunk_meta.insert("hideFromScrollback".into(), serde_json::json!(true));
        }
        let update = acp::SessionUpdate::UserMessageChunk(
            acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
                text.to_string(),
            )))
            .meta(Some(chunk_meta)),
        );
        let notification_meta = self.build_notification_meta();
        let notification = acp::SessionNotification::new(self.session_info.id.clone(), update)
            .meta(notification_meta.as_object().cloned());
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::Update(
                crate::session::storage::SessionUpdate::Acp(Box::new(notification)),
            ));
    }
    /// Whether `id` is a task of this session's scheduler. A scheduler that cannot answer counts as yes, so the
    /// control runs and reports the error instead of the text going to the model.
    pub(crate) async fn names_a_scheduled_task(&self, id: Option<&str>) -> bool {
        use fuigo_tools::implementations::fuigo_build::scheduler::types::SchedulerCommand;
        let Some(handle) = self.scheduler_handle_live.get() else {
            return true;
        };
        let (reply, snapshot) = oneshot::channel();
        if handle.0.send(SchedulerCommand::List { reply }).is_err() {
            return true;
        }
        snapshot.await.map_or(true, |snapshot| {
            snapshot
                .tasks
                .iter()
                .any(|task| Some(task.id.as_str()) == id)
        })
    }
    /// `/loop pause|resume|run <word>`: the control when `<word>` is a task of this session (a subagent keeps the
    /// control, which reports that the owning session manages tasks), else the prompt that schedules the text.
    pub(in crate::session) async fn decide_loop_task_word(
        &self,
        control: crate::extensions::task::SchedulerControl,
        prompt: Box<SlashCommandOutcome>,
    ) -> SlashCommandOutcome {
        if self.startup_hints.is_subagent || self.names_a_scheduled_task(control.task_id()).await {
            SlashCommandOutcome::Scheduler(Ok(control))
        } else {
            *prompt
        }
    }
    #[cfg(test)]
    pub(crate) async fn handle_prompt(
        self: &Arc<Self>,
        prompt_id: &str,
        prompt_blocks: Vec<acp::ContentBlock>,
        prompt_mode: PromptMode,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<crate::upload::manifest::ArtifactTracker>,
        prompt_client_identifier: Option<String>,
        prompt_screen_mode: Option<String>,
        verbatim: bool,
        send_now: bool,
        json_schema: Option<serde_json::Value>,
        persist_ack: Option<oneshot::Sender<()>>,
        parsed_prompt_tx: Option<oneshot::Sender<ParsedPromptInfo>>,
    ) -> PromptTurnResult {
        self.handle_turn_input(TurnInputRequest {
            prompt_id: prompt_id.to_string(),
            input_origin: InputOrigin::from_prompt_id(prompt_id),
            prompt_blocks,
            prompt_mode,
            trace_gcs_config,
            artifact_tracker,
            client_identifier: prompt_client_identifier,
            screen_mode: prompt_screen_mode,
            verbatim,
            send_now,
            json_schema,
            persist_ack,
            parsed_prompt_tx,
            traceparent: None,
        })
        .await
    }
    pub(super) async fn handle_turn_input(
        self: &Arc<Self>,
        request: TurnInputRequest,
    ) -> PromptTurnResult {
        let span = tracing::info_span!(
            "session.handle_prompt",
            session_id = %self.session_info.id.0,
            prompt_id = %request.prompt_id,
            prompt_length = tracing::field::Empty,
            command_name = tracing::field::Empty,
            command_source = tracing::field::Empty,
        );
        if let Some(ref tp) = request.traceparent {
            fuigo_file_utils::trace_context::link_span_to_meta(
                &span,
                &serde_json::json!({ "traceparent": tp }),
            );
        }
        // A command hook's mark is bound to this prompt, and dropped on every exit that does not reach the
        // prompt's end (a cancel drops this future, so the guard does it).
        {
            let mut s = self.file_state_tracker.shell_snapshots().lock().await;
            s.turn_open = true;
            s.hook_ran_in_turn = false;
        }
        let _hook_turn = HookTurn(self.as_ref());
        let result = self.handle_turn_input_inner(request).instrument(span).await;
        if result.is_err() {
            // An error returned before the common outcome handling (image persistence, prompt parsing, the
            // execution budget) would otherwise leave `turn_started` unclosed, and the next load would call the
            // reported error a turn lost with its process. A no-op when the outcome handling already closed it.
            self.events.close_open_turn(
                crate::session::events::TurnOutcomeLabel::Error,
                None,
                None,
            );
        }
        result
    }
    async fn handle_turn_input_inner(
        self: &Arc<Self>,
        request: TurnInputRequest,
    ) -> PromptTurnResult {
        let (was_terminal, wake_exempt) = {
            let prompt = self.refusal_prompt.lock().unwrap();
            (
                prompt.state == fuigo_sampling_types::refusal::PromptState::Terminal,
                prompt.wake_exempt,
            )
        };
        let terminal = was_terminal && !wake_exempt;
        let starts_prompt = matches!(
            request.input_origin.as_prompt_origin(),
            super::super::PromptOrigin::User
        ) || (self.startup_hints.parent_session_id.is_some()
            && matches!(
                request.input_origin.as_prompt_origin(),
                super::super::PromptOrigin::ParentAgentMessage { .. }
            ));
        if terminal && !starts_prompt {
            self.hold_terminal_wake(&request).await?;
            if let Some(ack) = request.persist_ack {
                let _ = ack.send(());
            }
            return ok_end_turn(0, None);
        }
        if starts_prompt {
            self.clear_terminal_prompt()?;
        }
        *self.tool_context.turn_limit.lock() = None;
        {
            // A new prompt starts a fresh monitor, but the opener's wait cap lives as long as the session
            let mut prompt = self.refusal_prompt.lock().unwrap();
            *prompt = fuigo_sampling_types::refusal::PromptSM {
                wait_capped: prompt.wait_capped,
                retry_limit_set: prompt.retry_limit_set,
                ..fuigo_sampling_types::refusal::PromptSM::new(false)
            };
        }
        super::sampler_turn::bind_refusal_prompt(
            &self.session_info.id.to_string(),
            &self.refusal_prompt,
        );
        if was_terminal
            && matches!(
                request.input_origin.as_prompt_origin(),
                super::super::PromptOrigin::User
            )
        {
            super::sampler_turn::user_turn_cleared_hold();
        }
        let _active = fuigo_telemetry::activity::TURNS_ACTIVE.enter();
        let TurnInputRequest {
            prompt_id,
            mut input_origin,
            prompt_blocks,
            prompt_mode,
            trace_gcs_config,
            artifact_tracker,
            client_identifier: prompt_client_identifier,
            screen_mode: prompt_screen_mode,
            verbatim,
            send_now,
            json_schema,
            mut persist_ack,
            parsed_prompt_tx,
            traceparent: _,
        } = request;
        let prompt_id = prompt_id.as_str();
        // S1 (1.0.47): the paths the human typed (the full text blocks, before any offload or truncation) exempt
        // their own outside changes. No other origin adds authority.
        if input_origin.as_prompt_origin().adds_typed_paths() {
            let text = user_prompt_text(&prompt_blocks);
            let shell_cwd = self.rebuild_spec.terminal_backend.get_shell_cwd().await;
            self.permissions.note_user_text(
                &text,
                &self.session_info.cwd_path(),
                shell_cwd.as_deref(),
            );
        }
        let handle_prompt_start = std::time::Instant::now();
        let prompt_length: usize = prompt_blocks
            .iter()
            .map(|b| match b {
                acp::ContentBlock::Text(t) => t.text.len(),
                _ => 0,
            })
            .sum();
        tracing::Span::current().record("prompt_length", prompt_length as i64);
        *self.active_skill.lock() = None;
        // P186c: tell this session's user, once per broken version, that the admin policy is locked down (or no longer is)
        let admin_notices = self
            .admin_policy_watch
            .check(crate::session::admin_policy_watch::TURN_START_BUDGET)
            .await;
        for message in admin_notices {
            self.send_fuigo_notification_transient(FuigoSessionUpdate::ConfigNotice { message });
        }
        self.tell_sandbox_notices();
        fuigo_telemetry::unified_log::info(
            "shell.handle_prompt.start",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "prompt_id": prompt_id,
                "block_count": prompt_blocks.len(),
            })),
        );
        let policy = input_origin.policy();
        self.ship_guard
            .begin_turn(prompt_id, policy.authority.is_human_intent());
        self.open_subagent_spawn_admission();
        if let Some(completion_id) = input_origin.completion_id() {
            self.mark_completions_reported(&[completion_id]).await;
            if let Some(reservations) = &self.tool_context.task_completion_reservations {
                reservations.release(completion_id);
            }
        }
        if policy.authority.is_human_intent() {
            self.invalidate_side_calls_for_new_prompt();
        }
        self.ensure_session_disk_writable().await?;
        self.signals_handle().increment_turn();
        let prompt_mode =
            self.resolve_turn_prompt_mode(input_origin.as_prompt_origin(), prompt_mode);
        *self.turn_start_prompt_mode.lock() = prompt_mode;
        *self.turn_prompt_mode.lock() = prompt_mode;
        let _turn_active_guard =
            TurnActiveGuard::activate(self.tool_context.is_turn_active.as_ref());
        let _session_turn_active_guard = TurnActiveGuard::activate(Some(&self.session_turn_active));
        let turn_start_input =
            fuigo_agent_lifecycle::TurnStartInput::new(input_origin.is_synthetic());
        for contributor in self.extension_registry.turn_lifecycle_contributors() {
            contributor
                .on_turn_start_with_policy(&turn_start_input, policy)
                .await;
        }
        if let Ok(mut pending) = self.rewind_pending_prompt.lock()
            && let Some(prev_text) = pending.take()
        {
            let new_text = prompt_blocks.iter().fold(String::new(), |mut acc, b| {
                if let acp::ContentBlock::Text(t) = b {
                    acc.push_str(&t.text);
                }
                acc
            });
            if new_text.trim() == prev_text.trim() {
                self.signals_handle().record_regeneration();
            } else {
                self.signals_handle().record_edit_and_retry();
            }
        }
        let send_as_text = crate::extensions::prompt_meta::send_as_text(&prompt_blocks);
        // S2.3: `!cmd` runs a shell, and only a typed prompt (human authority) may start one. Runtime-control, model-authored
        // and peer prompts ignore the meta and are handled as their text (bang-controls, decision 40 part 1).
        if policy.authority.is_human_intent()
            && !send_as_text
            && let Some(bash_command) = Self::extract_bash_command(&prompt_blocks)
        {
            return self
                .handle_direct_bash_command(prompt_id, bash_command, &prompt_blocks)
                .await;
        }
        let mut pending_skills = None;
        let original_prompt_text = prompt_blocks.iter().fold(String::new(), |mut acc, b| {
            if let acp::ContentBlock::Text(t) = b {
                acc.push_str(&t.text);
            }
            acc
        });
        let loop_fire_mode = if self.rebuild_spec.scheduler_background_loops {
            LoopFireMode::Detached
        } else {
            LoopFireMode::InSession
        };
        let (resolved, slash_skills, workflow_registry) = match policy.authority {
            InputAuthority::HumanIntent if send_as_text => (Ok(prompt_blocks), Vec::new(), None),
            InputAuthority::HumanIntent => {
                let slash_skills = self.slash_skills_for_resolve().await;
                let skill_rewrite = if crate::session::is_cursor_user_template(
                    &self.agent.borrow().definition().user_message_template,
                ) {
                    slash_commands::SkillSlashRewrite::Passthrough
                } else {
                    slash_commands::SkillSlashRewrite::RewriteToRun
                };
                let availability = self.command_availability().await;
                // Only a slash prompt can name a workflow; skip the disk scan otherwise.
                let (workflow_registry, named_workflows) =
                    match crate::session::slash_authority::resolve(
                        policy.authority,
                        &prompt_blocks,
                        &[],
                    ) {
                        crate::session::slash_authority::AuthorityResolution::NotSlash => {
                            (None, Vec::new())
                        }
                        _ => {
                            let (registry, listings) = self.named_workflow_snapshot();
                            (Some(registry), listings)
                        }
                    };
                let resolved = slash_commands::resolve_human_intent(
                    prompt_blocks,
                    &slash_skills,
                    availability,
                    skill_rewrite,
                    &named_workflows,
                    loop_fire_mode,
                );
                (resolved, slash_skills, workflow_registry)
            }
            InputAuthority::ModelAuthoredUntrusted
            | InputAuthority::RuntimeControl
            | InputAuthority::PeerUntrusted => {
                match crate::session::slash_authority::resolve(
                    policy.authority,
                    &prompt_blocks,
                    slash_commands::BUILTIN_COMMANDS,
                ) {
                    crate::session::slash_authority::AuthorityResolution::StaticBuiltin(
                        action,
                    ) => (Err(SlashCommandOutcome::Builtin(action)), Vec::new(), None),
                    crate::session::slash_authority::AuthorityResolution::ModelAuthoredSkillCandidate {
                        command_name,
                        args,
                    } if policy.authority == InputAuthority::ModelAuthoredUntrusted => {
                        let command_name = command_name.to_string();
                        let args = args.to_string();
                        let slash_skills = self.slash_skills_for_resolve().await;
                        let availability = self
                            .command_availability_for_skill_projection()
                            .await;
                        let bridge = self.tool_bridge_handle();
                        let has_skill_loader = bridge
                            .tool_for_kind(fuigo_tools::types::tool::ToolKind::Read)
                            .await
                            .is_some()
                            || bridge
                                .tool_for_kind(fuigo_tools::types::tool::ToolKind::Skill)
                                .await
                                .is_some();
                        let resolved = slash_commands::resolve_model_authored_skill(
                            prompt_blocks,
                            &command_name,
                            &args,
                            &slash_skills,
                            availability,
                            has_skill_loader,
                        );
                        (resolved, slash_skills, None)
                    }
                    crate::session::slash_authority::AuthorityResolution::ModelAuthoredSkillCandidate {
                        ..
                    } => {
                        unreachable!("runtime control cannot produce a model-authored candidate")
                    }
                    crate::session::slash_authority::AuthorityResolution::NotSlash
                    | crate::session::slash_authority::AuthorityResolution::Inert => {
                        (Ok(prompt_blocks), Vec::new(), None)
                    }
                    crate::session::slash_authority::AuthorityResolution::HumanIntent {
                        ..
                    } => {
                        unreachable!("non-human authority cannot resolve as HumanIntent")
                    }
                }
            }
        };
        let resolved = match resolved {
            Err(SlashCommandOutcome::SchedulerTaskOrPrompt { control, prompt }) => {
                Err(self.decide_loop_task_word(control, prompt).await)
            }
            other => other,
        };
        let prompt_blocks = match resolved {
            Ok(blocks) => blocks,
            Err(SlashCommandOutcome::SchedulerTaskOrPrompt { .. }) => {
                unreachable!("a task control or prompt is decided above")
            }
            Err(SlashCommandOutcome::Scheduler(action)) => {
                self.persist_host_turn_user_echo(&original_prompt_text, &input_origin);
                self.mark_front_message_committed().await;
                let message = match action {
                    _ if self.startup_hints.is_subagent => {
                        "Scheduler controls require the owning session.".into()
                    }
                    Ok(action) => action
                        .execute(self.scheduler_handle_live.clone())
                        .await
                        .unwrap_or_else(|error| error),
                    Err(usage) => usage.to_owned(),
                };
                self.send_host_turn_slash_command_output(&message).await;
                return ok_end_turn(0, None);
            }
            Err(SlashCommandOutcome::Builtin(action)) => {
                // Defence in depth: a subagent shares its parent's permission handle and configuration, so no origin
                // may change them from inside a subagent session.
                if self.startup_hints.is_subagent && action.changes_permissions_or_config() {
                    self.mark_front_message_committed().await;
                    self.send_host_turn_slash_command_output(&format!(
                        "/{} is not available in a subagent session.",
                        action.command_name()
                    ))
                    .await;
                    return ok_end_turn(0, None);
                }
                let text_block =
                    |text: String| acp::ContentBlock::Text(acp::TextContent::new(text));
                let slash_used = fuigo_telemetry::events::SlashCommandUsed {
                    command: action.command_name().to_string(),
                    args_provided: action.args_provided(),
                };
                {
                    let span = tracing::Span::current();
                    span.record("command_name", action.command_name());
                    span.record("command_source", "builtin");
                }
                match action {
                    BuiltinAction::GoalSet {
                        objective,
                        token_budget,
                    } => {
                        fuigo_telemetry::session_ctx::log_event(slash_used);
                        let reminder = self.setup_goal(&objective, token_budget).await;
                        vec![text_block(reminder)]
                    }
                    BuiltinAction::GoalResume => {
                        fuigo_telemetry::session_ctx::log_event(slash_used);
                        match self.resume_goal().await {
                            GoalResumeOutcome::Inference { reminder, user_msg } => {
                                self.send_slash_command_output(&user_msg).await;
                                vec![text_block(reminder)]
                            }
                            GoalResumeOutcome::Message(msg) => {
                                self.persist_host_turn_user_echo(
                                    &original_prompt_text,
                                    &input_origin,
                                );
                                self.mark_front_message_committed().await;
                                self.send_host_turn_slash_command_output(&msg).await;
                                return ok_end_turn(0, None);
                            }
                        }
                    }
                    BuiltinAction::WorkflowLaunch { name, input } => {
                        let Some(workflow_registry) = workflow_registry.as_ref() else {
                            unreachable!("workflow slash commands require human authority")
                        };
                        self.persist_host_turn_user_echo(&original_prompt_text, &input_origin);
                        self.mark_front_message_committed().await;
                        let msg = self
                            .launch_named_workflow(workflow_registry, &name, &input)
                            .await;
                        self.send_host_turn_slash_command_output(&msg).await;
                        return ok_end_turn(0, None);
                    }
                    _ => {
                        if policy.authority.is_human_intent() {
                            self.persist_host_turn_user_echo(&original_prompt_text, &input_origin);
                        }
                        return self
                            .execute_builtin_slash_command(action, input_origin.peer_terminal())
                            .await;
                    }
                }
            }
            Err(SlashCommandOutcome::InvokeSkill {
                blocks: original_blocks,
                skills: parsed_skills,
            }) => {
                if let Some(first) = parsed_skills.first() {
                    *self.active_skill.lock() = Some(first.name.clone());
                    let span = tracing::Span::current();
                    span.record("command_name", first.name.as_str());
                    span.record(
                        "command_source",
                        if first.plugin_name.is_some() {
                            "plugin"
                        } else {
                            "skill"
                        },
                    );
                }
                for sk in &parsed_skills {
                    if policy.authority.is_human_intent() {
                        self.ship_guard.on_typed_skill(&sk.name, &sk.args);
                    }
                    fuigo_telemetry::session_ctx::log_event(
                        fuigo_telemetry::events::SlashCommandUsed {
                            command: sk.name.clone(),
                            args_provided: !sk.args.is_empty(),
                        },
                    );
                    fuigo_telemetry::session_ctx::log_event(
                        fuigo_telemetry::events::SkillDispatched {
                            skill_name: sk.name.clone(),
                            plugin_source: sk.plugin_name.clone(),
                            trigger: fuigo_telemetry::events::SkillTrigger::SlashCommand,
                        },
                    );
                    let skill_source = if sk.plugin_name.is_some() {
                        "plugin"
                    } else {
                        crate::session::telemetry::skill_source_label(
                            &sk.skill_path,
                            self.session_info.cwd.as_str(),
                        )
                    };
                    tracing::info_span!(
                        "skill.activated",
                        skill_name = %sk.name,
                        invocation_trigger = "slash_command",
                        skill_source = skill_source,
                    )
                    .in_scope(|| {});
                    if let Some(ref pname) = sk.plugin_name {
                        fuigo_telemetry::session_ctx::log_event(
                            fuigo_telemetry::events::PluginUsed {
                                plugin_id: pname.clone(),
                                plugin_name: pname.clone(),
                                skill_name: Some(sk.name.clone()),
                                hook_event: None,
                                success: true,
                            },
                        );
                        tracing::info_span!(
                            "plugin.used",
                            plugin_name = %pname,
                            skill_name = %sk.name,
                        )
                        .in_scope(|| {});
                    }
                }
                pending_skills = slash_commands::build_skill_information_for_refs(
                    &parsed_skills,
                    &slash_skills,
                    &self.session_id_string(),
                )
                .await;
                original_blocks
            }
        };
        *self.doom_loop_turn_tally.lock() = Default::default();
        self.retain_timed_out_image_strips_for_new_turn();
        self.turn_stream_drained.lock().clear();
        self.events.begin_turn();
        let model_id = self.current_model_id().await;
        let turn_number = self.chat_state_handle.get_prompt_index().await as u64;
        self.current_turn_number.set(turn_number);
        self.transient_retries_prompt_total.set(0);
        self.compaction.overflow_compactions_since_response.set(0);
        self.transient_episode_start.set(None);
        let yolo_mode = self.permissions.is_yolo_mode();
        let msg_count = self.chat_state_handle.get_conversation_len().await;
        let redirect_kind = if policy.authority.is_human_intent() {
            self.events.take_prior_redirect_kind()
        } else {
            None
        };
        // A lost turn from a previous process whose marker is still being written (its recovery outlived the append
        // bound) is closed first, so this turn's `turn_started` never lands inside it.
        // Through the actor's writer (design F5 §5.4.2); a test actor built without one has no session folder to close.
        if let Some(writer) = self.rebuild_spec.session_writer.as_ref() {
            crate::session::interrupted_turn::close_deferred_turn_before_new_turn(writer);
        }
        self.emit_event(crate::session::events::Event::TurnStarted {
            session_id: self.session_id_string(),
            turn_number,
            model_id: model_id.clone(),
            yolo_mode,
            conversation_message_count: msg_count,
            session_relationship: crate::session::events::SessionRelationship::Primary,
            schema_version: crate::session::events::EVENT_SCHEMA_VERSION.into(),
            redirect_kind,
            prompt_id: Some(prompt_id.to_owned()),
        });
        self.observability_bridge
            .emit(
                fuigo_tool_protocol::session_event::SessionEvent::TurnStarted {
                    turn_number,
                    model_id: model_id.clone(),
                    yolo_mode,
                },
            )
            .await;
        self.send_before_turn_event(fuigo_tool_protocol::turn_hook::BeforeTurnPayload {
            turn_number: self.chat_state_handle.get_prompt_index().await as u64,
            model_id: model_id.clone(),
            yolo_mode: self.permissions.is_yolo_mode(),
            conversation_message_count: msg_count,
            session_relationship: fuigo_tool_protocol::turn_hook::DEFAULT_SESSION_RELATIONSHIP
                .to_string(),
            schema_version: crate::session::events::EVENT_SCHEMA_VERSION.to_string(),
        })
        .await;
        let turn_idx = self.chat_state_handle.get_prompt_index().await as u64;
        fuigo_telemetry::session_ctx::log_session_event(crate::agent::session_metrics::Turn {
            session_id: self.session_info.id.0.to_string(),
            turn_number: turn_idx,
        });
        let current_prompt_index = self.chat_state_handle.get_prompt_index().await;
        fuigo_telemetry::session_ctx::begin_prompt_id();
        // Bind the existing logical goal, or this explicit prompt, before title
        // generation or normal inference can consume its completion capacity.
        let budget = fuigo_sampler::execution_budget::process_budget()
            .map_err(crate::acp_error::internal_error)?;
        let opened_goal = self
            .goal_tracker
            .lock()
            .snapshot()
            .filter(|goal| goal.status == crate::session::goal_tracker::GoalStatus::Active)
            .map(|goal| goal.goal_id.clone());
        let _execution = if crate::session::execution_state::should_track_execution(
            budget.is_some(),
            opened_goal.is_some(),
            self.max_turns.is_some(),
            self.tool_context.task_output_token_budget.is_some(),
            self.startup_hints.execution_parent_grant.is_some(),
        ) {
            {
                let max_calls = budget
                    .as_ref()
                    .and_then(|budget| budget.remaining_calls())
                    .unwrap_or(u64::MAX);
                let goal_id = opened_goal.clone();
                let deadline_ms =
                    budget
                        .as_ref()
                        .and_then(|budget| budget.remaining())
                        .map(|remaining| {
                            chrono::Utc::now().timestamp_millis().saturating_add(
                                i64::try_from(remaining.as_millis()).unwrap_or(i64::MAX),
                            )
                        });
                let limits = {
                    let tracker = self.goal_tracker.lock();
                    let goal = tracker.snapshot().filter(|goal| {
                        goal.status == crate::session::goal_tracker::GoalStatus::Active
                    });
                    crate::session::execution_state::TokenLimits {
                        total: goal
                            .and_then(|goal| goal.token_budget)
                            .and_then(|limit| u64::try_from(limit).ok()),
                        initial_total: goal
                            .map(|goal| goal.tokens_used_high_water.max(0) as u64)
                            .unwrap_or(0),
                        output: self
                            .tool_context
                            .task_output_token_budget
                            .as_ref()
                            .and_then(|budget| budget.remaining()),
                    }
                };
                // `max_tool_rounds` is the durable mirror of `--max-turns`, so it carries the SAME
                // number: the loop spends the flag as N executable tool rounds and then stops with
                // `MaxTurnsReached` (`next_turn > limit`, below). `Snapshot::tool_rounds` and the
                // loop's `tool_turn_count` step together, so a mirror of N-1 refuses the last round
                // the user paid for - at `--max-turns 1`, every round. `max_turns_bound_tests` pins
                // both halves. Both counters are THIS session's: a foreground child inherits the
                // bound for rounds of its own (`resolve_subagent_max_turns`) and its actions are
                // this record's liabilities (`Change::ChildTools`), not its rounds, so a parent
                // that spawned a child still has every one of its N rounds when the child returns.
                // P89: an active goal's turns share one record keyed by the goal id; `open_goal`
                // reopens it after a turn that was only interrupted, and refuses (with the reason
                // and the remedy) one a limit stopped. Any other turn is its own execution.
                let session_id = self.session_info.id.to_string();
                let max_tool_rounds = self.max_turns.map(|limit| limit as u64);
                let parent_grant = self.startup_hints.execution_parent_grant.clone();
                let tx = &self.notifications.persistence_tx;
                let opened = match &goal_id {
                    Some(goal_id) => {
                        crate::session::execution_state::Execution::open_goal(
                            tx,
                            &session_id,
                            goal_id,
                            prompt_id,
                            max_calls,
                            deadline_ms,
                            max_tool_rounds,
                            limits,
                            parent_grant,
                        )
                        .await
                    }
                    None => {
                        crate::session::execution_state::Execution::open(
                            tx,
                            &session_id,
                            prompt_id,
                            prompt_id,
                            max_calls,
                            deadline_ms,
                            max_tool_rounds,
                            limits,
                            parent_grant,
                        )
                        .await
                    }
                };
                Some(opened.map_err(|error| {
                    if let Some(denial) = crate::session::execution_state::budget_denial_of(&error)
                    {
                        // A spent limit (P44, P89): a denial, not a storage failure.
                        return denial.to_acp_error();
                    }
                    if let Some(ended) = crate::session::execution_state::goal_ended_of(&error) {
                        return crate::acp_error::execution_incomplete(ended.0);
                    }
                    crate::acp_error::session_storage("Execution state could not be made durable")
                })?)
            }
        } else {
            None
        };
        let mut chunk_meta = serde_json::Map::new();
        chunk_meta.insert("modelId".into(), serde_json::json!(model_id));
        chunk_meta.insert(
            "promptIndex".into(),
            serde_json::json!(current_prompt_index),
        );
        if input_origin
            .as_prompt_origin()
            .hide_user_echo_from_scrollback()
        {
            chunk_meta.insert("hideFromScrollback".into(), serde_json::json!(true));
        }
        // A turn the runtime started on its own is not offered by the rewind picker (it lists what the user typed)
        if input_origin.is_synthetic() {
            chunk_meta.insert(
                crate::session::storage::AUTOMATIC_TURN_META_KEY.into(),
                serde_json::json!(true),
            );
        }
        let user_chunk_meta = Some(chunk_meta);
        let text = prompt_blocks.iter().fold(String::new(), |mut acc, b| {
            if let acp::ContentBlock::Text(t) = b {
                acc.push_str(&t.text);
            }
            acc
        });
        // S1.4: model-authored and peer text never reach the `UserPromptSubmit` gate, so a hook can be neither
        // satisfied nor bypassed by it.
        // A subagent task keeps running the (observe-only in a subagent) gate exactly as before the origin existed.
        let mut prompt_hook_context = Vec::new();
        let prompt_block = if !matches!(
            policy.authority,
            InputAuthority::ModelAuthoredUntrusted | InputAuthority::PeerUntrusted
        ) || matches!(
            input_origin.as_prompt_origin(),
            super::super::PromptOrigin::SubagentTask
                | super::super::PromptOrigin::UnverifiedScheduled
        ) {
            let (prompt_gate_verdict, gate_context) = self
                .dispatch_prompt_submit_hook(
                    fuigo_hooks::event::HookPayload::UserPromptSubmit {
                        prompt: Some(text.clone()),
                        shell_command: None,
                        subagent_type: self.subagent_type_label(),
                        origin: input_origin
                            .as_prompt_origin()
                            .hook_origin_tag()
                            .map(str::to_owned),
                        peer_sender: None,
                        peer_claimed_mode: None,
                    },
                    Some(prompt_id),
                )
                .await;
            match (
                self.should_enforce_prompt_block(input_origin.as_prompt_origin()),
                prompt_gate_verdict,
            ) {
                (true, fuigo_hooks::result::PromptDecision::Block { reason, hook_name }) => {
                    Some((hook_name, reason))
                }
                (false, fuigo_hooks::result::PromptDecision::Block { reason, hook_name }) => {
                    tracing::info!(%hook_name, %reason, "user_prompt_submit block ignored for non-user origin");
                    self.send_hook_annotation(
                            &format!(
                        "\u{26a0} Prompt block requested by {} (not enforced for this origin): {reason}",
                        fuigo_hooks::config::hook_display_name(&hook_name)
                    ),
                        )
                        .await;
                    None
                }
                (enforced, fuigo_hooks::result::PromptDecision::Allow) => {
                    // Only a prompt the user typed can carry hook context to the model, as the block is enforced only for it.
                    if enforced {
                        prompt_hook_context = gate_context;
                    }
                    None
                }
            }
        } else {
            None
        };
        let mut skill_outcome = None;
        // Lives to the end of this turn (or its cancellation), then ends the foreground file runs it delivered.
        let mut _file_runs_end = None;
        if prompt_block.is_some() {
            if let Some(ack) = persist_ack.take() {
                let _ = ack.send(());
            }
        } else {
            _file_runs_end = Some(super::reminders::FileRunsEnd {
                scheduler: self.scheduler_handle_live.clone(),
                task_ids: self
                    .deliver_changed_files_reminders(
                        matches!(
                            input_origin.as_prompt_origin(),
                            super::super::PromptOrigin::UnverifiedScheduled
                        )
                        .then_some(original_prompt_text.as_str()),
                    )
                    .await,
            });
            // SessionStart context opens the conversation ahead of the first accepted prompt, as in Claude Code. The wait
            // ends at the parked deadline; a hook still running then stays parked and its context lands on a later turn.
            // Polled in place (no borrow held across the await) so a turn cancelled while waiting leaves it for the next.
            let start_deadline = self
                .session_start_context
                .borrow()
                .as_ref()
                .map(|(d, _)| *d);
            let start_context = match start_deadline {
                None => Vec::new(),
                Some(deadline) => tokio::time::timeout_at(
                    deadline,
                    std::future::poll_fn(|cx| {
                        let mut slot = self.session_start_context.borrow_mut();
                        let Some((_, rx)) = slot.as_mut() else {
                            return std::task::Poll::Ready(Vec::new());
                        };
                        std::future::Future::poll(std::pin::Pin::new(rx), cx).map(|context| {
                            *slot = None;
                            context.unwrap_or_default()
                        })
                    }),
                )
                .await
                .unwrap_or_default(),
            };
            for context in &start_context {
                self.chat_state_handle
                    .push_user_message(self.wrap_hook_note(
                        fuigo_hooks::event::HookEventName::SessionStart,
                        HookNoteKind::Context,
                        &context.hook_name,
                        &context.text,
                    ));
            }
            self.chat_state_handle.increment_prompt_index();
            *self.tool_context.prompt_index.lock().await = current_prompt_index;
            self.tool_context
                .active_message_parent_prompt_index
                .store(current_prompt_index, std::sync::atomic::Ordering::Release);
            self.file_state_tracker
                .begin_prompt(current_prompt_index)
                .await;
            // F3 §3.3: the start snapshot runs alongside prompt assembly and the first model call.
            self.shell_snapshot_begin().await;
            let trimmed = text.trim().to_string();
            if !trimmed.is_empty()
                || prompt_blocks
                    .iter()
                    .any(|block| matches!(block, acp::ContentBlock::Image(_)))
            {
                self.chat_state_handle.cache_prompt_text(trimmed);
            }
            // The session's snapshot lock is held for the turn start, from before the first echo until the chat item is
            // written and flushed: the guard's drop ends it on every exit (an invalid prompt, a failed image save, a cancel,
            // a panic), so a fork never waits on a turn that is gone (P135, K17).
            let snapshot_turn = crate::session::persistence::SnapshotTurn::begin(
                &self.notifications.persistence_tx,
            );
            let crate::session::prompt_parser::ParsedPrompt {
                mut context,
                query,
                skill_information: _,
                images: mut raw_images,
                is_cursor,
                mut read_notices,
            } = match parse_prompt_with_skills(
                &prompt_blocks,
                self.tool_context.cwd.to_path_buf(),
                &self.session_info,
                // `@file` expands for human-typed text only (`file_expansion_allowed`); model-, tool- and schedule-influenced text never does.
                policy.authority,
                verbatim,
                self.is_cursor_harness(),
                String::new(),
                Some(self.read_gate().await),
            )
            .await
            {
                Ok(v) => v,
                Err(err) => {
                    tracing::warn!("Invalid prompt: {}", err.message);
                    return Err(err);
                }
            };
            // Only text a human typed may name image files for disk recovery: a scheduled, task, subagent or notification
            // text can be model- or tool-influenced.
            let recovered = if crate::extensions::prompt_meta::dictated(&prompt_blocks)
                || !policy.authority.is_human_intent()
            {
                0
            } else {
                crate::session::placeholder_images::recover_orphan_placeholders(
                    &query,
                    &mut raw_images,
                    &self.session_info.cwd_path(),
                )
            };
            if recovered > 0 {
                tracing::info!(
                    session_id = %self.session_info.id,
                    recovered,
                    "server-side placeholder fallback: loaded orphan image(s) from disk",
                );
            }
            let query =
                crate::session::placeholder_images::strip_paths_from_image_placeholders(query);
            let query = if send_now && !verbatim {
                fuigo_interjection_core::frame_user_turn(
                    fuigo_interjection_core::INTERJECTION_NOTE,
                    &query,
                )
            } else {
                query
            };
            for message in read_notices {
                self.send_fuigo_notification(FuigoSessionUpdate::ConfigNotice { message })
                    .await;
            }
            let (user_images, image_indices) = self
                .normalize_images_with_notices(&mut context, raw_images, is_cursor)
                .await;
            // A peer body is text only: no inline base64 image extraction.
            let (query, extra_images) =
                if !self.is_cursor_harness() && !input_origin.as_prompt_origin().is_peer() {
                    let extraction = fuigo_tools::util::base64_images::extract_base64_images(query);
                    if extraction.images.is_empty() {
                        (extraction.text, Vec::new())
                    } else {
                        let cleaned_text = extraction.text;
                        let count = extraction.images.len();
                        tracing::info!(
                            session_id = %self.session_info.id,
                            count,
                            "base64 images extracted from user query",
                        );
                        let acp_imgs: Vec<agent_client_protocol::ImageContent> = extraction
                            .images
                            .into_iter()
                            .map(|img| {
                                agent_client_protocol::ImageContent::new(img.data, img.mime_type)
                            })
                            .collect();
                        let nr = crate::session::image_normalize::normalize_images(acp_imgs, false)
                            .await;
                        if !nr.re_encode_fallbacks.is_empty() {
                            tracing::warn!(
                                session_id = %self.session_info.id,
                                notes = %nr.re_encode_fallbacks.join(" "),
                                "Extracted user query image kept original after re-encode failure",
                            );
                        }
                        (cleaned_text, nr.images)
                    }
                } else {
                    (query, Vec::new())
                };
            let echo_mode = user_echo_mode(prompt_id, &input_origin);
            let mut saved_images = image_indices
                .into_iter()
                .zip(&user_images)
                .filter(|_| !self.is_cursor_harness())
                .peekable();
            let mut image_index = 0;
            let mut saved_echo = false;
            for block in &prompt_blocks {
                let saved = if matches!(block, acp::ContentBlock::Image(_)) {
                    image_index += 1;
                    saved_images
                        .next_if(|(index, _)| *index + 1 == image_index)
                        .map(|(_, image)| acp::ContentBlock::Image(image.clone()))
                } else {
                    Some(block.clone())
                };
                saved_echo |= saved.is_some();
                self.emit_prompt_echo(Some(block), saved, &user_chunk_meta, echo_mode);
            }
            for image in saved_images.map(|(_, image)| image).chain(&extra_images) {
                saved_echo = true;
                self.emit_prompt_echo(
                    None,
                    Some(acp::ContentBlock::Image(image.clone())),
                    &user_chunk_meta,
                    echo_mode,
                );
            }
            if !saved_echo && image_index > 0 {
                self.emit_prompt_echo(
                    None,
                    Some(acp::ContentBlock::Text(acp::TextContent::new(""))),
                    &user_chunk_meta,
                    echo_mode,
                );
            }
            let skill_info = self
                .dispatch_skill_forks(
                    pending_skills,
                    &mut input_origin.dispatches,
                    &mut skill_outcome,
                )
                .await
                .unwrap_or_default();
            let assembled = crate::session::prompt_parser::ParsedPrompt::assemble_parts_with_skills(
                &context,
                &query,
                &skill_info,
                is_cursor,
            );
            let pre_truncation_text = assembled.clone();
            let (user_message, truncated_local_path) = if verbatim {
                (assembled, None)
            } else {
                self.maybe_truncate_large_prompt_with_skills(
                    context,
                    query,
                    skill_info,
                    is_cursor,
                    current_prompt_index,
                )
                .await
            };
            let was_truncated = truncated_local_path.is_some();
            if let Some(tx) = parsed_prompt_tx {
                let _ = tx.send(ParsedPromptInfo {
                    text: user_message.clone(),
                    full_text: if was_truncated {
                        Some(pre_truncation_text)
                    } else {
                        None
                    },
                    local_path: truncated_local_path,
                });
            }
            // The content chunk feeds the first-prompt title generator and the search index. Peer text must not
            // title the session (S1.7: a title is the owner's, never the sender's), so a peer turn sends it empty.
            let content_chunk_blocks = if input_origin.as_prompt_origin().is_peer() {
                Vec::new()
            } else {
                prompt_blocks.to_vec()
            };
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::ContentChunk(PersistenceContentChunk::new(
                    content_chunk_blocks,
                )));
            let model_id = self
                .chat_state_handle
                .get_sampling_config()
                .await
                .map(|c| c.model)
                .unwrap_or_default();
            if policy.analytics.is_human_prompt()
                && (self.telemetry_enabled || fuigo_telemetry::external::is_active())
            {
                let effective_client_identifier =
                    prompt_client_identifier.or_else(|| self.client_identifier.clone());
                let ev = fuigo_telemetry::events::PromptSubmitted {
                    prompt_length: user_message.len(),
                    model_id,
                    client_identifier: effective_client_identifier,
                    screen_mode: prompt_screen_mode,
                    prompt_text: None,
                };
                fuigo_telemetry::session_ctx::log_event_dual(self.telemetry_enabled, ev);
            }
            self.await_inherited_mcp_registration().await;
            if starts_prompt {
                self.deliver_held_wakes().await?;
            }
            self.maybe_inject_mcp_reminder().await;
            self.maybe_inject_date_rollover_reminder().await;
            self.inject_plan_mode_reminders().await;
            self.inject_resumed_tasks_reminder();
            if policy.authority.is_human_intent() {
                if let Some(gate) = &self.tool_context.task_wake_suppressed {
                    gate.set(false);
                }
                fuigo_telemetry::unified_log::info(
                    "shell.task_wake.gate_cleared",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({ "reason": "handle_prompt_user_start" })),
                );
                self.consume_deferred_completions_for_user_turn().await;
            }
            self.drain_between_turn_completions().await;
            self.inject_workflow_status_reminder().await;
            let user_message = if user_images.is_empty() {
                user_message
            } else if self.is_cursor_harness() {
                self.transcribe_user_images(user_message, &user_images)
                    .await?
            } else {
                let writer = self.rebuild_spec.session_writer.as_ref().ok_or_else(|| {
                    crate::acp_error::session_storage(
                        "no session writer: the images cannot be saved".to_string(),
                    )
                })?;
                crate::session::image_describe::persist_and_prepend_image_files(
                    writer,
                    &user_images,
                    &user_message,
                )
                .map_err(|e| {
                    crate::acp_error::session_storage(format!(
                        "failed to save user images to assets dir: {e}"
                    ))
                })?
            };
            let attached_image_refs = if self.is_cursor_harness() {
                Vec::new()
            } else {
                crate::session::placeholder_images::attached_image_references(&user_images)
            };
            self.tool_bridge_handle()
                .update_resource(fuigo_tools::types::resources::AttachedImages(
                    attached_image_refs,
                ))
                .await;
            if trace_gcs_config.is_some() {
                self.chat_state_handle.begin_turn_capture();
            }
            let mut user_chat = match input_origin.as_prompt_origin() {
                super::super::PromptOrigin::User | super::super::PromptOrigin::SubagentTask => {
                    let mut item = ConversationItem::user(
                        self.maybe_apply_interrupt_envelope(user_message, verbatim),
                    );
                    if let Some(interrupt) = self
                        .events
                        .take_prior_interrupt_category()
                        .and_then(crate::session::events::prior_turn_interrupt_from_cancellation)
                    {
                        item.set_prior_turn_interrupt(interrupt);
                    }
                    item
                }
                origin => super::held_wakes::item_for_origin(origin, user_message),
            };
            if self.head_holder_owed.replace(false) {
                user_chat.mark_project_files_withheld();
            }
            user_chat.set_prompt_index(current_prompt_index);
            if !self.is_cursor_harness() {
                for image in &user_images {
                    user_chat.add_image(pick_user_image_url(image));
                }
                for image in &extra_images {
                    user_chat.add_image(format!("data:{};base64,{}", image.mime_type, image.data));
                }
            }
            // The commit runs as its own task, which ends the snapshot hold once the chat item has been handed to the
            // persistence actor. A cancel that drops this turn mid-commit would otherwise end the hold first (the guard's
            // drop reaches the persistence actor at once, while the chat-state actor forwards the queued chat item later), and
            // a fork could snapshot the echo without its chat item (Astra P135 r1 H1).
            let commit_chat_state = self.chat_state_handle.clone();
            let commit = tokio::spawn(async move {
                let pushed = commit_chat_state.push_user_message_and_ack(user_chat).await;
                drop(snapshot_turn);
                pushed
            });
            if matches!(commit.await, Ok(Some(()))) {
                self.mark_front_message_committed().await;
                let (flush_tx, flush_rx) = oneshot::channel();
                if self
                    .notifications
                    .persistence_tx
                    .send(PersistenceMsg::FlushAndAck {
                        respond_to: flush_tx,
                    })
                    .is_ok()
                    && matches!(flush_rx.await, Ok(Ok(())))
                {
                    if let Some(ack) = persist_ack {
                        let _ = ack.send(());
                    }
                } else {
                    tracing::error!(
                        session_id = %self.session_info.id.0,
                        prompt_id = %crate::session::cron_fire_tickets::loggable_prompt_id(prompt_id),
                        "user prompt flush barrier failed"
                    );
                }
            } else {
                tracing::error!(
                    session_id = %self.session_info.id.0,
                    prompt_id = %crate::session::cron_fire_tickets::loggable_prompt_id(prompt_id),
                    "user prompt commit skipped: chat-state actor unavailable"
                );
            }
            // Delivered like PostToolUse context: a tagged untrusted note right behind the prompt, before sampling.
            for context in &prompt_hook_context {
                self.chat_state_handle
                    .push_user_message(self.wrap_hook_note(
                        fuigo_hooks::event::HookEventName::UserPromptSubmit,
                        HookNoteKind::Context,
                        &context.hook_name,
                        &context.text,
                    ));
            }
        }
        let turn_scope_guard =
            TurnSubagentScopeGuard::new(self.current_prompt_id.clone(), prompt_id.to_string());
        let turn_model_id = self.current_model_id().await;
        let doom_event_model = turn_model_id.clone();
        let turn_timer = std::time::Instant::now();
        let mut result = if let Some(outcome) = skill_outcome
            && let Some(stop) = self.tool_turn_outcome(outcome).await
        {
            Ok(stop)
        } else if let Some((hook_name, reason)) = prompt_block {
            // A blocked prompt never begins (its index is the next prompt's), so its hook marks no prompt.
            self.file_state_tracker
                .shell_snapshots()
                .lock()
                .await
                .hook_ran_in_turn = false;
            self.state.lock().await.arm_hook_block_hold();
            if let Some(kind) = redirect_kind {
                self.events.set_prior_redirect_kind(kind);
            }
            fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::HookBlocked {
                hook_name: hook_name.clone(),
                cause: fuigo_telemetry::events::HookBlockCause::PromptBlocked,
            });
            self.send_hook_annotation(&format!(
                "\u{26a0} Prompt blocked by {}: {reason}",
                fuigo_hooks::config::hook_display_name(&hook_name)
            ))
            .await;
            Ok(TurnOutcome::Cancelled {
                category: Some(crate::session::events::CancellationCategory::HookDenied),
                context: Some(crate::session::commands::CancellationContext {
                    hook_name: Some(hook_name),
                    reason: Some(reason),
                    ..Default::default()
                }),
            })
        } else {
            let mut round_trace = trace_gcs_config;
            let mut round_artifact = artifact_tracker;
            let mut stop_continuations_this_turn: u32 = 0;
            let mut salvage =
                super::length_salvage::LengthSalvage::new(self.length_salvage_budget());
            loop {
                if self.goal_harness_enabled() {
                    let goal_loop_active = self.goal_tracker.lock().status()
                        == Some(crate::session::goal_tracker::GoalStatus::Active);
                    self.set_goal_loop_active_resource(goal_loop_active).await;
                }
                let round = self
                    .process_conversation_turn_with_recovery(
                        prompt_id,
                        round_trace.take(),
                        round_artifact.take(),
                        json_schema.clone(),
                        &mut salvage,
                    )
                    .await;
                // One single-line record per failed turn, inside this prompt's span
                // The turn functions no longer use `#[instrument(err)]`: its `Display` spread an object `data` over several lines, twice
                if let Err(e) = &round {
                    crate::sampling::error::log_turn_error(e);
                }
                if !matches!(round, Ok(TurnOutcome::Completed { .. })) {
                    break round;
                }
                if matches!(
                    round,
                    Ok(TurnOutcome::Completed {
                        stop: CompletedStop::Refusal(_),
                        ..
                    })
                ) {
                    self.auto_pause_goal_if_active_with_message(
                        crate::session::goal_tracker::GoalPauseReason::Infra,
                        "The model provider refused this goal round. Use /goal resume to retry."
                            .to_string(),
                    )
                    .await;
                    break round;
                }
                let goal_active = laziness_injection_active(
                    self.goal_harness_enabled(),
                    self.goal_tracker.lock().status(),
                );
                if goal_active {
                    if self.has_runnable_queued_user_row().await {
                        fuigo_telemetry::unified_log::info(
                            "shell.goal.yielded_to_queued_input",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({ "prompt_id": prompt_id })),
                        );
                        tracing::info!(
                            "goal turn: yielding to queued user prompts; continuation re-arms \
                             at turn end"
                        );
                        break round;
                    }
                    // Existing origins keep the id-based test they had before peer messages
                    // (a stranded row can carry an `interject-fallback-` id with a synthetic
                    // stored origin, and that must still take the standalone branch). A peer
                    // message is treated here exactly like a user prompt: while a goal
                    // continuation is pending it runs standalone, so text from another session
                    // can never continue, pause or end this session's goal.
                    let id_origin = crate::session::PromptOrigin::from_prompt_id(prompt_id);
                    // The id alone never decides: the stored origin must agree (a client id such as `task-completed-x`
                    // is a user prompt and runs standalone).
                    let id_says_synthetic = id_origin.is_synthetic()
                        && input_origin.is_synthetic()
                        && !matches!(id_origin, crate::session::PromptOrigin::PeerMessage { .. });
                    if id_says_synthetic || !self.has_pending_goal_continuation().await {
                        let decision = if self.goal_runs_on_workflow_engine() {
                            self.run_goal_round_end().await
                        } else {
                            self.run_goal_round_end_legacy().await
                        };
                        if let GoalRoundDecision::Continue(directive) = decision {
                            salvage.round_boundary();
                            self.inject_goal_continuation_message(directive).await;
                            continue;
                        }
                    } else {
                        tracing::info!(
                            "goal turn: user prompt runs standalone; a queued continuation \
                             resumes the goal"
                        );
                    }
                }
                match self
                    .run_stop_gate(prompt_id, stop_continuations_this_turn)
                    .await
                {
                    StopGateDecision::AllowStop => break round,
                    StopGateDecision::KeepWorking { feedback } => {
                        stop_continuations_this_turn += 1;
                        salvage.round_boundary();
                        self.chat_state_handle
                            .push_user_message(ConversationItem::stop_hook_feedback(feedback));
                    }
                }
            }
        };
        if matches!(
            result,
            Ok(TurnOutcome::Cancelled { .. }) | Ok(TurnOutcome::MaxTurnsReached { .. })
        ) {
            self.cancel_running_turn_subagents(prompt_id);
        }
        // P144: the runtime limit (`FUIGO_MAX_RUNTIME_SECS`) had passed when this turn ended. The
        // in-flight request's timeout ends at the deadline, so the turn can end cancelled or failed
        // before the supervisor's cancel reaches it; either way the limit ended the run, so it ends as
        // the runtime limit's typed denial (`fuigo -p` exits 3, B4), like the cancel rail does
        // (`cancel_running_task`). Judged the moment the turn returns, before any reporting or
        // cleanup, so a failure that happened before the deadline keeps its own cause, and every
        // consumer below sees the same result. A typed denial, an execution receipt and a failure the
        // provider answered with its own cause are kept. Either deadline counts: the transport clamps
        // to the earlier of the process deadline and the execution's durable one.
        // The clocks are read the moment the turn returns, before any await below (the snapshot is a
        // persistence round trip that can itself cross the deadline).
        let ended_at_ms = chrono::Utc::now().timestamp_millis();
        let limit_passed = deadline_passed(
            runtime_limit_passed(),
            _execution.as_ref().and_then(|execution| {
                fuigo_sampling_types::ExecutionAdmission::remaining_time(&**execution)
            }),
        );
        let ended_state = match &_execution {
            Some(execution) => execution.snapshot().await.ok(),
            None => None,
        };
        // The budget a finalized turn ended on, judged at that same moment, not after the cleanup
        // below: that can cross the deadline and would relabel a call-limit answer as the runtime limit.
        let finalization_denial = ended_state.as_ref().and_then(|state| {
            crate::session::execution_state::budget_finalization_denial_at(state, ended_at_ms)
        });
        if ends_at_runtime_limit(limit_passed, &result) {
            let rule = crate::acp_error::ExecutionBudgetRule::RuntimeLimit;
            result = Err(match &ended_state {
                Some(state) => crate::session::execution_state::budget_denial(state, rule),
                None => crate::acp_error::ExecutionBudgetDenial::without_token_figures(rule),
            }
            .to_acp_error());
        }
        let mut flush_error = self.flush_to_disk().await.err();
        self.file_state_tracker
            .end_prompt(&self.tool_context.fs, current_prompt_index)
            .await;
        // F3 §3.3: the end snapshot lands on the point before its row is sent, so one row carries the whole window.
        self.shell_snapshot_end(current_prompt_index).await;
        if let Some(mut rewind_point) = self
            .file_state_tracker
            .get_rewind_point(current_prompt_index)
            .await
        {
            rewind_point.normalize_to_relative(self.tool_context.cwd.as_ref());
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::RewindPoint(rewind_point));
            if flush_error.is_none() {
                flush_error = self.flush_to_disk().await.err();
            }
        }
        if matches!(
            &result,
            Ok(TurnOutcome::Completed { .. }) | Ok(TurnOutcome::StationarityEnded { .. })
        ) && let Err(error) = self.disk_full_acp_error(flush_error.as_ref())
        {
            result = Err(error);
        }
        let turn_duration_ms =
            super::turn_task::elapsed_ms_saturating(turn_timer, std::time::Instant::now());
        let handle_prompt_elapsed_ms = handle_prompt_start.elapsed().as_millis() as u64;
        fuigo_telemetry::unified_log::info(
            "shell.handle_prompt.done",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "prompt_id": prompt_id,
                "total_elapsed_ms": handle_prompt_elapsed_ms,
                "turn_elapsed_ms": turn_duration_ms,
                "pre_turn_ms": handle_prompt_elapsed_ms.saturating_sub(turn_duration_ms),
                "ok": result.is_ok(),
            })),
        );
        let turn_tool_count = self.events.tool_count_this_turn();
        let bridge_outcome = turn_result_to_hook_outcome(&result);
        self.observability_bridge
            .emit(
                fuigo_tool_protocol::session_event::SessionEvent::TurnEnded {
                    turn_number: current_prompt_index as u64,
                    outcome: bridge_outcome,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                },
            )
            .await;
        match &result {
            Ok(TurnOutcome::Completed { stop, .. }) => {
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Completed,
                    None,
                    None,
                );
                if let CompletedStop::Refusal(explanation) = stop {
                    self.report_turn_end(
                        prompt_id,
                        TurnEnd::Failed {
                            error: fuigo_hooks::event::StopFailureKind::InvalidRequest,
                            error_details: None,
                            last_assistant_message: (!explanation.is_empty())
                                .then(|| explanation.clone()),
                        },
                    );
                }
                self.send_after_turn_event(fuigo_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: fuigo_tool_protocol::turn_hook::TurnHookOutcome::Completed,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: None,
                    cancellation_context: None,
                })
                .await;
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::TurnCompleted {
                    outcome: fuigo_telemetry::events::Outcome::Completed,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id,
                    cancellation_category: None,
                    error_category: None,
                });
            }
            Ok(TurnOutcome::StationarityEnded { .. }) => {
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Completed,
                    None,
                    None,
                );
                self.send_after_turn_event(fuigo_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: fuigo_tool_protocol::turn_hook::TurnHookOutcome::Completed,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: Some(
                        crate::session::commands::ACTION_STATIONARITY_CATEGORY.to_string(),
                    ),
                    cancellation_context: None,
                })
                .await;
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::TurnCompleted {
                    outcome: fuigo_telemetry::events::Outcome::Completed,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id,
                    cancellation_category: Some(
                        crate::session::commands::ACTION_STATIONARITY_CATEGORY.to_string(),
                    ),
                    error_category: None,
                });
            }
            Ok(TurnOutcome::Cancelled { category, context }) => {
                let context_json = context.as_ref().and_then(|c| serde_json::to_value(c).ok());
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Cancelled,
                    *category,
                    context_json.clone(),
                );
                if let Some(cause) = category
                    && crate::session::events::prior_turn_interrupt_from_cancellation(*cause)
                        .is_some()
                {
                    self.events.set_prior_interrupt_category(*cause);
                }
                self.send_after_turn_event(fuigo_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: fuigo_tool_protocol::turn_hook::TurnHookOutcome::Cancelled,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: cancellation_category_to_wire_string(*category),
                    cancellation_context: context_json,
                })
                .await;
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::TurnCompleted {
                    outcome: fuigo_telemetry::events::Outcome::Cancelled,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id,
                    cancellation_category: category
                        .map(|c| crate::session::commands::meta_category_str(c).to_string()),
                    error_category: None,
                });
            }
            Ok(TurnOutcome::MaxTurnsReached { limit }) => {
                tracing::info!(limit, "turn ended: max_turns reached");
                self.emit_turn_ended(
                    crate::session::events::TurnOutcomeLabel::Cancelled,
                    None,
                    Some(serde_json::json!({
                        "reason": "max_turns_reached",
                        "limit": limit,
                    })),
                );
                self.send_after_turn_event(fuigo_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: fuigo_tool_protocol::turn_hook::TurnHookOutcome::Cancelled,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: None,
                    cancellation_context: Some(serde_json::json!({
                        "reason": "max_turns_reached",
                        "limit": limit,
                    })),
                })
                .await;
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::TurnCompleted {
                    outcome: fuigo_telemetry::events::Outcome::Cancelled,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id,
                    cancellation_category: Some(
                        crate::session::commands::MAX_TURNS_REACHED_CATEGORY.to_string(),
                    ),
                    error_category: None,
                });
            }
            Err(err) => {
                self.emit_turn_ended(crate::session::events::TurnOutcomeLabel::Error, None, None);
                self.send_after_turn_event(fuigo_tool_protocol::turn_hook::AfterTurnPayload {
                    turn_number: current_prompt_index as u64,
                    outcome: fuigo_tool_protocol::turn_hook::TurnHookOutcome::Error,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id.clone(),
                    written_repo_paths: Vec::new(),
                    cancellation_category: None,
                    cancellation_context: None,
                })
                .await;
                let error_category = Self::classify_turn_error(err);
                fuigo_telemetry::session_ctx::log_session_event(
                    fuigo_telemetry::events::ApiError {
                        error_category: error_category.clone(),
                        model_id: turn_model_id.clone(),
                        status_code: None,
                        duration_ms: Some(turn_duration_ms),
                    },
                );
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::TurnCompleted {
                    outcome: fuigo_telemetry::events::Outcome::Error,
                    duration_ms: turn_duration_ms,
                    tool_call_count: turn_tool_count,
                    model_id: turn_model_id,
                    cancellation_category: None,
                    error_category: Some(error_category),
                });
                self.report_turn_end(
                    prompt_id,
                    TurnEnd::Failed {
                        error: Self::stop_failure_error_type(err),
                        error_details: Self::turn_error_detail(err),
                        last_assistant_message: Some(Self::format_turn_error_message(err)),
                    },
                );
            }
        }
        fuigo_telemetry::session_ctx::log_session_event(
            crate::agent::session_metrics::TurnCompletedLifecycle {
                session_id: self.session_info.id.0.to_string(),
                turn_number: current_prompt_index as u64,
            },
        );
        let doom_tally = std::mem::take(&mut *self.doom_loop_turn_tally.lock());
        if doom_tally.detected() {
            let summary = doom_tally.detection_summary();
            fuigo_telemetry::session_ctx::log_session_event(
                crate::agent::session_metrics::DoomLoopDetected {
                    session_id: self.session_info.id.0.to_string(),
                    turn_number: current_prompt_index as u64,
                    trigger_count: doom_tally.triggers.len() as u32,
                    detector_kinds: summary.detector_kinds,
                    channels: summary.channels,
                    tightest_tail_threshold: summary.tightest_tail_threshold,
                    max_exact_sequence_tokens: summary.max_exact_sequence_tokens,
                    max_exact_repeat_count: summary.max_exact_repeat_count,
                    recovery_attempts: doom_tally.attempts,
                    model: doom_event_model.clone(),
                },
            );
        }
        if doom_tally.fired() {
            fuigo_telemetry::session_ctx::log_session_event(
                crate::agent::session_metrics::DoomLoopRecovery {
                    session_id: self.session_info.id.0.to_string(),
                    turn_number: current_prompt_index as u64,
                    attempts: doom_tally.attempts,
                    accepted_after_budget: doom_tally.accepted_after_budget,
                    top_trigger: doom_tally.top_trigger,
                    model: doom_event_model,
                },
            );
        }
        match &result {
            Ok(TurnOutcome::Completed { .. }) | Ok(TurnOutcome::StationarityEnded { .. }) => {
                for contributor in self.extension_registry.turn_lifecycle_contributors() {
                    contributor
                        .on_turn_done(&fuigo_agent_lifecycle::TurnDoneInput)
                        .await;
                }
            }
            Ok(TurnOutcome::Cancelled { .. }) | Ok(TurnOutcome::MaxTurnsReached { .. }) => {
                self.notify_turn_abort(
                    self.turn_report.epoch(),
                    fuigo_agent_lifecycle::TurnAbortReason::Interrupted,
                )
                .await;
            }
            Err(err) => {
                let message = crate::sampling::error::acp_error_text(err);
                let input = fuigo_agent_lifecycle::TurnErrorInput { message: &message };
                for contributor in self.extension_registry.turn_lifecycle_contributors() {
                    contributor.on_turn_error(&input).await;
                }
            }
        }
        let usage = self.freeze_prompt_usage(prompt_id).await;
        self.persist_live_usage().await;
        if let Some(execution) = &_execution {
            let state = execution
                .snapshot()
                .await
                .map_err(|_| crate::acp_error::session_storage("Execution state unavailable"))?;
            let goal_active = self.goal_tracker.lock().status()
                == Some(crate::session::goal_tracker::GoalStatus::Active);
            let succeeded = matches!(
                &result,
                Ok(TurnOutcome::Completed {
                    stop: CompletedStop::EndTurn,
                    ..
                })
            );
            if crate::session::execution_state::should_terminalize(
                goal_active,
                succeeded,
                state.phase,
            ) {
                execution
                    .record_edited_paths(self.chat_state_handle.get_agent_edited_paths().await)
                    .await
                    .map_err(|_| {
                        crate::acp_error::session_storage("Execution evidence not durable")
                    })?;
                let receipt = execution
                    .terminal_after(turn_end_of(&result))
                    .await
                    .map_err(|_| {
                        crate::acp_error::session_storage("Execution terminal receipt not durable")
                    })?;
                if receipt.partial && matches!(&result, Ok(TurnOutcome::Completed { .. })) {
                    // P144: a turn the loop finalized on a budget ended because that budget left no
                    // room for more work, so it reports as that budget's denial (`fuigo -p` exits 3,
                    // B4), still carrying the receipt. The budget was judged when the turn returned
                    // (`finalization_denial`), before cleanup, off the record still in `Finalizing`.
                    result = Err(match &finalization_denial {
                        Some(denial) => {
                            crate::acp_error::execution_receipt_denial_error(&receipt, denial)
                        }
                        None => crate::acp_error::execution_receipt_error(&receipt),
                    });
                }
            }
        }
        // P195 (K25): a headless run (`fuigo -p`) whose goal's token budget this turn's answer spent. An interactive session
        // carries on to the goal harness's turn-end check, which stops the goal budget-limited; a headless run has no later
        // turn, so the run ended at this answer because the budget did and reports it as the budget's typed denial (exit 3).
        // The goal is stopped here, by the same transition the turn-end check would make, so the error that follows is not
        // read as an infrastructure failure that pauses a goal still active. A goal harness's in-turn round check may have
        // stopped it already: that counts when the goal was Active as this turn opened.
        if self.attach_non_interactive.get()
            && matches!(
                &result,
                Ok(TurnOutcome::Completed {
                    stop: CompletedStop::EndTurn,
                    ..
                })
            )
            && let Some(denial) = self.goal_budget_spent_denial().await.or_else(|| {
                opened_goal
                    .as_deref()
                    .and_then(|goal_id| self.goal_budget_stopped_denial(goal_id))
            })
        {
            // The answer completed: say so on the error, with its structured output, so the headless run still
            // writes the answer in its one result document instead of an error document without it.
            let structured = match &result {
                Ok(TurnOutcome::Completed {
                    structured_output: Some(so),
                    ..
                }) => Some(match so {
                    Ok(v) => serde_json::json!({ "value": v }),
                    Err(e) => serde_json::json!({ "error": e }),
                }),
                _ => None,
            };
            let mut err = denial.to_acp_error();
            if let Some(serde_json::Value::Object(data)) = err.data.as_mut() {
                data.insert(
                    "answer_completed".to_string(),
                    serde_json::Value::Bool(true),
                );
                if let Some(structured) = structured {
                    data.insert("answer_structured_output".to_string(), structured);
                }
            }
            result = Err(err);
        }
        drop(turn_scope_guard);
        match result {
            Ok(outcome) => {
                self.chat_state_handle.flush();
                let total_tokens = self.chat_state_handle.get_total_tokens().await;
                let (stop_reason, mut snapshot, completion_kind, structured_output) = match outcome
                {
                    TurnOutcome::Completed {
                        snapshot,
                        structured_output,
                        stop,
                        ..
                    } => (
                        match stop {
                            CompletedStop::Refusal(_) => acp::StopReason::Refusal,
                            CompletedStop::MaxTokens => acp::StopReason::MaxTokens,
                            CompletedStop::EndTurn => acp::StopReason::EndTurn,
                        },
                        *snapshot,
                        PromptCompletionKind::Completed,
                        structured_output,
                    ),
                    TurnOutcome::StationarityEnded { snapshot, .. } => (
                        acp::StopReason::EndTurn,
                        *snapshot,
                        PromptCompletionKind::StationarityEnded,
                        None,
                    ),
                    TurnOutcome::Cancelled { category, context } => (
                        acp::StopReason::Cancelled,
                        None,
                        PromptCompletionKind::Cancelled { category, context },
                        None,
                    ),
                    TurnOutcome::MaxTurnsReached { limit } => (
                        acp::StopReason::Cancelled,
                        None,
                        PromptCompletionKind::MaxTurnsReached { limit },
                        None,
                    ),
                };
                if let Some(snapshot) = snapshot.as_mut() {
                    self.apply_prompt_modes_to_snapshot(snapshot);
                }
                Ok(crate::session::commands::PromptTurnOk {
                    left_out: Default::default(),
                    stop_reason,
                    total_tokens,
                    turn_snapshot: snapshot,
                    completion_kind,
                    structured_output,
                    usage,
                    tool_overrides: None,
                })
            }
            Err(e) => Err(crate::sampling::error::attach_prompt_usage(e, usage)),
        }
    }
    /// Wait for turn-blocking subagents (up to [`SUBAGENT_USAGE_DRAIN`] on the
    /// turn task), snapshot, clear sticky. Background children never gate the
    /// drain: the prompt report is marked incomplete immediately and their
    /// spend reaches the session ledger when they finish.
    /// Cancel intentionally skips this multi-second drain (actor-loop safety).
    #[tracing::instrument(
        name = "session.freeze_prompt_usage",
        skip_all,
        fields(session_id = %self.session_info.id.0, prompt_id = %crate::session::cron_fire_tickets::loggable_prompt_id(prompt_id))
    )]
    pub(super) async fn freeze_prompt_usage(
        &self,
        prompt_id: &str,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        self.freeze_prompt_usage_bounded(prompt_id, SUBAGENT_USAGE_DRAIN)
            .await
    }
    /// [`freeze_prompt_usage`] with an explicit drain bound, for tests.
    pub(super) async fn freeze_prompt_usage_bounded(
        &self,
        prompt_id: &str,
        max_wait: std::time::Duration,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        let drain = self
            .drain_subagent_usage_for_prompt_bounded(prompt_id, max_wait)
            .await;
        self.finalize_usage_from_outcome(prompt_id, drain).await
    }
    /// Must run on the turn task, not the session actor loop, so folds can land.
    pub(super) async fn drain_subagent_usage_for_prompt_bounded(
        &self,
        prompt_id: &str,
        max_wait: std::time::Duration,
    ) -> UsageDrainOutcome {
        let Some(tx) = &self.tool_context.subagent_event_tx else {
            return UsageDrainOutcome {
                fail_closed: false,
                background_live: false,
                sticky_report: false,
            };
        };
        let coordinator_gone = || {
            tracing::warn!(
                prompt_id,
                "outstanding subagent query failed; treating usage as incomplete"
            );
            UsageDrainOutcome {
                fail_closed: true,
                background_live: false,
                sticky_report: false,
            }
        };
        let (respond_to, rx) = tokio::sync::oneshot::channel();
        if tx
            .send(SubagentEvent::WaitPromptDrained(
                SubagentWaitPromptDrainedRequest {
                    parent_session_id: self.session_id_string(),
                    prompt_id: prompt_id.to_string(),
                    respond_to,
                },
            ))
            .is_err()
        {
            return coordinator_gone();
        }
        match tokio::time::timeout(max_wait, rx).await {
            Ok(Ok(reply)) => UsageDrainOutcome {
                fail_closed: false,
                background_live: reply.background_live,
                sticky_report: reply.subagent_usage_not_applied,
            },
            Ok(Err(_)) => coordinator_gone(),
            Err(_) => {
                tracing::warn!(
                    prompt_id,
                    max_wait_ms = max_wait.as_millis() as u64,
                    "subagent usage drain timed out; usage may under-count"
                );
                UsageDrainOutcome {
                    fail_closed: true,
                    background_live: false,
                    sticky_report: false,
                }
            }
        }
    }
    pub(super) async fn snapshot_prompt_usage_marked(
        &self,
        incomplete: bool,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        let actor_background_spend = self
            .unattributed_background_usage
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let shared_background_spend = self
            .tool_context
            .unattributed_background_usage
            .swap(false, std::sync::atomic::Ordering::Relaxed);
        let incomplete = incomplete || actor_background_spend || shared_background_spend;
        match self.chat_state_handle.try_get_prompt_usage().await {
            Ok(ledger) => {
                let incomplete = incomplete || ledger.as_ref().is_some_and(|l| l.incomplete);
                crate::extensions::notification::PromptUsage::project_from_ledger(
                    ledger.as_ref(),
                    incomplete,
                )
            }
            Err(()) => {
                crate::extensions::notification::PromptUsage::project_from_ledger(None, true)
            }
        }
    }
    /// When freeze did not attach: incomplete if billed or may under-count; else omit.
    pub(super) async fn error_path_usage_fallback(
        &self,
        prompt_id: &str,
    ) -> Option<crate::extensions::notification::PromptUsage> {
        let may_undercount = Self::usage_incomplete_from_reply(
            self.outstanding_reply_for_prompt(prompt_id).await.as_ref(),
        );
        match self.chat_state_handle.try_get_prompt_usage().await {
            Ok(ledger) => crate::extensions::notification::PromptUsage::for_error_path(
                ledger.as_ref(),
                may_undercount,
            ),
            Err(()) => crate::extensions::notification::PromptUsage::for_error_path(None, true),
        }
    }
    /// Sticky incomplete for `prompt_id`, or the live pin when `None`.
    /// Returns true only if the coordinator acked the mark.
    pub(super) async fn mark_subagent_usage_not_applied(&self, prompt_id: Option<&str>) -> bool {
        let resolved = prompt_id
            .map(str::to_owned)
            .or_else(|| self.current_prompt_id.lock().ok().and_then(|g| g.clone()));
        let Some(pid) = resolved else {
            self.unattributed_background_usage
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.tool_context
                .unattributed_background_usage
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return false;
        };
        let Some(tx) = &self.tool_context.subagent_event_tx else {
            return false;
        };
        let (respond_to, ack) = tokio::sync::oneshot::channel();
        if tx
            .send(SubagentEvent::MarkUsageNotApplied(
                SubagentMarkUsageNotAppliedRequest {
                    parent_session_id: self.session_id_string(),
                    prompt_id: pid,
                    respond_to,
                },
            ))
            .is_err()
        {
            return false;
        }
        ack.await.is_ok()
    }
    /// Drain this session's buffered mid-turn monitor events (`drain_owned`; leader mode shares the buffer) into one hidden synthetic user message.
    /// The message is tagged `SyntheticReason::SystemReminder` so compaction/fork/pruning skip it.
    /// Deliberately a bare `push_user_message`, not `inject_synthetic_user_message`.
    /// The latter persists a `UserMessageChunk` to `updates.jsonl`, which resume replays; the raw XML would render as a user prompt.
    /// Clients see monitor events only via the structured `fuigo/monitor_event` channel.
    pub(crate) async fn inject_pending_monitor_events(&self) {
        let Some(buffer) = &self.tool_context.monitor_event_buffer else {
            return;
        };
        let mine = fuigo_tools::implementations::fuigo_build::monitor::types::drain_owned(
            buffer,
            Some(self.session_info.id.0.as_ref()),
        );
        if mine.is_empty() {
            return;
        }
        let Some(body) = fuigo_tools::reminders::task_completion::format_monitor_events(
            &mine,
            Some(&self.tool_context.task_output_tool_name),
        ) else {
            return;
        };
        let wrapped = fuigo_tools::reminders::wrap_reminder(&body);
        self.chat_state_handle
            .push_user_message(ConversationItem::system_reminder(wrapped));
        tracing::info!(
            session_id = %self.session_info.id.0,
            count = mine.len(),
            "injected mid-turn monitor events as hidden synthetic user message"
        );
    }
    /// Per-turn hook called from the event-loop completion handler after every turn finishes.
    /// Two terminal branches when the goal is `Active` (`goal_active_now == true`):
    ///
    /// 1. **Success.** Reset `goal_continuation_streak` to 0.
    ///    Then call `maybe_queue_goal_continuation` unless `suppress_goal_continuation` (stationarity silent EndTurn).
    ///    That helper verifies any pending completion via its turn-end drain and queues the continuation reminder if the goal is still `Active`.
    ///    It also runs the stop-detector to select the nudge flavor (generic vs. bail-specific) and emit `Event::GoalPrematureStopDetected`.
    /// 2. **Non-success.** Increment `goal_continuation_streak`.
    ///    At [`GOAL_CONTINUATION_BACKOFF_THRESHOLD`] consecutive hits, reset the streak and auto-pause with `GoalPauseReason::BackOff`.
    ///    No continuation is queued on this path: an infra-error / cancelled turn rarely carries a deliberate turn-final message.
    ///    Stop-detection lives on the success path inside `maybe_queue_goal_continuation`.
    ///
    /// When the goal is not `Active` (`goal_active_now == false`), both branches are skipped.
    /// Neither streak moves and the existing pause cause is preserved.
    /// In that case the doom-loop / infra-error branches in the event loop ran before this method and already moved the goal out of Active.
    pub(crate) async fn handle_turn_end(
        &self,
        turn_succeeded: bool,
        suppress_goal_continuation: bool,
    ) {
        let goal_active_now = laziness_injection_active(
            self.goal_harness_enabled(),
            self.goal_tracker.lock().status(),
        );
        if turn_succeeded && goal_active_now {
            self.goal_continuation_streak
                .store(0, std::sync::atomic::Ordering::Relaxed);
            if !suppress_goal_continuation {
                self.maybe_queue_goal_continuation().await;
            }
            return;
        }
        if !turn_succeeded && goal_active_now {
            let current_tokens = self.chat_state_handle.get_total_tokens().await as i64;
            if self.enforce_goal_token_budget(current_tokens).await {
                return;
            }
            let streak = self
                .goal_continuation_streak
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if streak >= GOAL_CONTINUATION_BACKOFF_THRESHOLD {
                self.goal_continuation_streak
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                self.auto_pause_goal_if_active(
                    crate::session::goal_tracker::GoalPauseReason::BackOff,
                )
                .await;
                self.send_slash_command_output(&format!(
                    "Goal auto-paused after {GOAL_CONTINUATION_BACKOFF_THRESHOLD} consecutive \
                     non-completing turns. The model is not making progress. \
                     Use /goal resume to retry or /goal clear to abandon."
                ))
                .await;
            }
        }
    }
    /// Wraps `process_conversation_turn` with auto-recovery for agents that opt in.
    ///
    /// Agents with a `completion_requirement` in their definition require the model to call a specific tool before finishing.
    /// If a prompt turn ends without that tool called, this method injects the recovery prompt and re-runs the turn with exponential backoff.
    ///
    /// Agents without `completion_requirement` bypass this entirely.
    #[tracing::instrument(
        name = "session.process_conversation_turn_with_recovery",
        skip_all,
        fields(req_id = %req_id, session_id = %self.session_info.id.0)
    )]
    pub(super) async fn process_conversation_turn_with_recovery(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
    ) -> Result<TurnOutcome, acp::Error> {
        StepSends::run_turn(self.run_with_recovery(
            req_id,
            trace_gcs_config,
            artifact_tracker,
            json_schema,
            salvage,
        ))
        .await
    }

    async fn run_with_recovery(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
    ) -> Result<TurnOutcome, acp::Error> {
        // A new turn's first retry-status mirror has no reasoning in front of it.
        self.turn_thought_text_emitted
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // P188: output a previous turn left behind is not this turn's to discard
        self.unaccepted_output.accept();
        let _ = self.compaction.auto_compact_suppressed.compare_exchange(
            crate::session::compaction_config::SUPPRESS_TURN,
            crate::session::compaction_config::SUPPRESS_NONE,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
        let mut step = ModelStep::default();
        // Release the agent borrow before inference can rebuild it.
        let recovery = self
            .agent
            .borrow()
            .completion_requirement()
            .and_then(|req| {
                req.recovery
                    .as_ref()
                    .map(|policy| (req.tool.clone(), req.reminder.clone(), policy.clone()))
            });
        let Some((required_tool, recovery_prompt, recovery)) = recovery else {
            return self
                .process_conversation_turn(
                    req_id,
                    trace_gcs_config,
                    artifact_tracker.as_ref(),
                    json_schema,
                    &mut *salvage,
                    &mut step,
                )
                .await;
        };
        let mut result = self
            .process_conversation_turn(
                req_id,
                trace_gcs_config.clone(),
                artifact_tracker.as_ref(),
                json_schema.clone(),
                &mut *salvage,
                &mut step,
            )
            .await;
        let mut attempt = 0u32;
        loop {
            match &result {
                Ok(
                    TurnOutcome::Cancelled { .. }
                    | TurnOutcome::MaxTurnsReached { .. }
                    | TurnOutcome::StationarityEnded { .. }
                    | TurnOutcome::Completed {
                        stop: CompletedStop::Refusal(_),
                        ..
                    },
                ) => return result,
                Err(err)
                    if crate::acp_error::ExecutionBudgetDenial::is_budget_denial(err)
                        || self.is_terminal_prompt_refusal(err) =>
                {
                    return result;
                }
                Ok(TurnOutcome::Completed { tools_called, .. })
                    if tools_called.contains(&required_tool) =>
                {
                    tracing::info!(
                        "Completion requirement satisfied after {} recovery attempt(s) \
                         (tool '{}' called) for session {}",
                        attempt,
                        required_tool,
                        self.session_info.id.0,
                    );
                    return result;
                }
                _ => {}
            }
            if !step.can_recover() {
                return result;
            }
            attempt += 1;
            let error_desc = match &result {
                Ok(_) => "Agent finished without completing required task".into(),
                Err(e) => format!("{e:?}"),
            };
            if attempt > recovery.max_retries {
                tracing::error!(
                    "Auto-recovery exhausted after {attempt} attempts for session {}: {error_desc}",
                    self.session_info.id.0,
                );
                self.send_fuigo_notification(FuigoSessionUpdate::AutoRecoveryExhausted {
                    attempts: attempt,
                    error: error_desc,
                })
                .await;
                return result;
            }
            let delay_ms = std::cmp::min(
                recovery.base_delay_ms * 2u64.pow(attempt.saturating_sub(1)),
                recovery.max_delay_ms,
            );
            let delay = std::time::Duration::from_millis(delay_ms);
            if !self.unaccepted_output.request_had_output()
                && step.first_send_at.is_some_and(|first| {
                    first.elapsed() + delay > fuigo_sampler::retry::RESEND_WINDOW
                })
            {
                return result;
            }
            tracing::warn!(
                "Auto-recovery attempt {}/{} for session {}: {error_desc}. Retrying in {}ms",
                attempt,
                recovery.max_retries,
                self.session_info.id.0,
                delay.as_millis(),
            );
            // P188: the restart resends the turn's request; whatever the failed one streamed is void. Announce it as the
            // resend it is, so the stamp in `send_fuigo_notification` voids that output on every client.
            if self.unaccepted_output.is_owed() {
                self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
                    crate::extensions::notification::RetryState::Retrying {
                        attempt,
                        max_retries: recovery.max_retries,
                        reason: format!("Auto-recovery: {error_desc}"),
                        error_type: None,
                        upstream: result
                            .as_ref()
                            .err()
                            .map(crate::sampling::error::upstream_from_acp)
                            .unwrap_or_default(),
                        verdicts: None,
                        discard_emitted: false,
                        message_id: None,
                        stream_start_ms: None,
                    },
                ))
                .await;
            }
            self.send_fuigo_notification(FuigoSessionUpdate::AutoRecoveryStarted {
                attempt,
                max_retries: recovery.max_retries,
                error: error_desc,
                delay_ms: delay.as_millis() as u64,
            })
            .await;
            sleep(delay).await;
            salvage.round_boundary();
            let recovery_message = ConversationItem::auto_recovery(recovery_prompt.clone());
            self.chat_state_handle.push_user_message(recovery_message);
            result = self
                .process_conversation_turn(
                    req_id,
                    trace_gcs_config.clone(),
                    artifact_tracker.as_ref(),
                    None,
                    &mut *salvage,
                    &mut step,
                )
                .await;
        }
    }
    pub(super) fn is_first_turn_memory_score_visible(score: f64) -> bool {
        format!("{score:.2}") != "0.00"
    }
    /// Compute the first-turn memory reminder, if one should be injected.
    ///
    /// A block persisted by an earlier session segment (a prior `--resume` process, or a turn before a compaction) is reused verbatim.
    /// See [`conversation_has_memory_context`] for why re-searching is harmful.
    ///
    /// [`conversation_has_memory_context`]: crate::session::helpers::memory_context::conversation_has_memory_context
    pub(crate) async fn first_turn_memory_reminder(&self) -> Option<String> {
        if self
            .memory
            .context_injected
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return None;
        }
        self.memory
            .context_injected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if !self.memory.initial_injection_config.enabled {
            tracing::info!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_INJECT: first-turn injection disabled by config"
            );
            crate::session::memory_observation::log_memory_injection(
                self.session_info.id.to_string(),
                fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Skipped,
                Default::default(),
            );
            return None;
        }
        let (Some(storage), Some(params)) =
            (self.memory.storage(), self.memory.backend_params.as_ref())
        else {
            crate::session::memory_observation::log_memory_injection(
                self.session_info.id.to_string(),
                fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Skipped,
                Default::default(),
            );
            return None;
        };
        let conversation = self.chat_state_handle.get_conversation().await;
        if crate::session::helpers::memory_context::conversation_has_memory_context(&conversation) {
            tracing::info!(
                target: fuigo_telemetry::memory_log::TARGET,
                "MEMORY_INJECT: existing memory-context block present in system message -- skipping re-injection to preserve prompt cache"
            );
            crate::session::memory_observation::log_memory_injection(
                self.session_info.id.to_string(),
                fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Skipped,
                Default::default(),
            );
            return None;
        }
        use fuigo_tools::types::memory_backend::MemoryBackend as _;
        let (injection_params, configured_min_score) =
            build_initial_injection_backend_params(params, &self.memory.initial_injection_config);
        let backend = crate::session::memory::MemoryBackendImpl::from_session_params(
            storage.clone(),
            &injection_params,
        );
        let raw_query =
            crate::session::helpers::session_compact::extract_last_real_user_query(&conversation)
                .unwrap_or_default();
        let was_greeting = raw_query.is_empty()
            || raw_query.len() < 20
            || crate::session::helpers::memory_context::is_greeting(&raw_query);
        let query = if was_greeting {
            "project conventions preferences architecture".to_string()
        } else {
            raw_query
        };
        let inject_start = std::time::Instant::now();
        let search_result = backend.search(&query, 6, configured_min_score).await;
        let (outcome, mut inject_results) = match search_result {
            Ok(results) if results.is_empty() => (
                fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Empty,
                results,
            ),
            Ok(results) => (
                fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Results,
                results,
            ),
            Err(error) => {
                tracing::warn!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    %error,
                    "MEMORY_INJECT_SEARCH: search failed"
                );
                (
                    fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Error,
                    Vec::new(),
                )
            }
        };
        inject_results.retain(|result| Self::is_first_turn_memory_score_visible(result.score));
        let outcome = if outcome
            == fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Results
            && inject_results.is_empty()
        {
            fuigo_telemetry::memory_telemetry::MemoryInjectionOutcome::Empty
        } else {
            outcome
        };
        let result_count = inject_results.len();
        let top_score = inject_results.first().map_or(0.0, |result| result.score);
        let total_snippet_chars = inject_results
            .iter()
            .map(|result| result.snippet.len())
            .sum();
        tracing::info!(
            target: fuigo_telemetry::memory_log::TARGET,
            configured_min_score,
            result_count,
            "MEMORY_INJECT_SEARCH: completed"
        );
        crate::session::memory_observation::log_memory_injection(
            self.session_info.id.to_string(),
            outcome,
            crate::session::memory_observation::MemoryInjectionMetrics {
                is_greeting_fallback: was_greeting,
                result_count,
                total_snippet_chars,
                top_score,
                configured_min_score,
                duration_ms: inject_start.elapsed().as_millis() as u64,
            },
        );
        crate::session::helpers::memory_context::format_memory_reminder_with_storage(
            &inject_results,
            &storage,
        )
    }
    /// Inspect `tool_calls` for a `StructuredOutput` call and decide the turn's next step, pushing the call's `tool_result` as a side effect.
    /// The pushed result is a correction, a retry error, or the terminal answer.
    /// Validates the args against `validator` and bumps `retries` on a non-conforming retry.
    async fn handle_structured_output_tool_call(
        &self,
        tool_calls: &mut Vec<fuigo_sampling_types::conversation::ToolCall>,
        validator: &Result<jsonschema::Validator, String>,
        retries: &mut u32,
    ) -> StructuredOutputStep {
        let Some(pos) = tool_calls
            .iter()
            .position(|tc| tc.name == STRUCTURED_OUTPUT_TOOL)
        else {
            return StructuredOutputStep::Proceed;
        };
        if tool_calls.len() > 1 {
            for tc in tool_calls
                .iter()
                .filter(|tc| tc.name == STRUCTURED_OUTPUT_TOOL)
            {
                self.chat_state_handle
                    .push_tool_result(ConversationItem::tool_result(
                        tc.id.as_ref().to_owned(),
                        "Call StructuredOutput alone, exactly once, after all other tools finish.",
                    ));
            }
            tool_calls.retain(|tc| tc.name != STRUCTURED_OUTPUT_TOOL);
            return StructuredOutputStep::Proceed;
        }
        let call_id = tool_calls[pos].id.as_ref().to_owned();
        let validated = validate_structured_output(validator, &tool_calls[pos].arguments);
        if let Err(err) = &validated
            && *retries < STRUCTURED_OUTPUT_MAX_RETRIES
        {
            *retries += 1;
            self.chat_state_handle
                .push_tool_result(ConversationItem::tool_result(
                    call_id,
                    format!("{err}\nFix the arguments and call StructuredOutput again."),
                ));
            return StructuredOutputStep::Retry;
        }
        self.chat_state_handle
            .push_tool_result(ConversationItem::tool_result(
                call_id,
                match &validated {
                    Ok(_) => "Structured output accepted.".to_string(),
                    Err(err) => err.clone(),
                },
            ));
        StructuredOutputStep::Complete(validated)
    }
    /// Single shell tool call whose parsed command is `true` (via ToolBridge).
    async fn is_run_true_step(
        &self,
        tool_calls: &[fuigo_sampling_types::conversation::ToolCall],
    ) -> bool {
        let [tc] = tool_calls else {
            return false;
        };
        let Ok(args) = serde_json::from_str::<serde_json::Value>(tc.arguments.as_ref()) else {
            return false;
        };
        let Ok(input) = self.tool_bridge_handle().try_parse(&tc.name, args).await else {
            return false;
        };
        match input {
            ToolInput::Bash(b) => command_is_true(&b.command),
            _ => false,
        }
    }
    async fn persist_live_usage(&self) {
        let Some(signals) = self.signals_handle().snapshot().await else {
            return;
        };
        if signals.turn_count == 0 {
            return;
        }
        match self.chat_state_handle.try_get_session_usage().await {
            Ok(ledger) => {
                let _ = self
                    .notifications
                    .persistence_tx
                    .send(PersistenceMsg::UsageTurn {
                        turn_number: signals.turn_count,
                        live: crate::session::usage_file::UsageSummary::from_ledger(&ledger),
                    });
            }
            Err(()) => {
                tracing::warn!(
                    turn_number = signals.turn_count,
                    "failed to snapshot session usage for persist"
                );
            }
        }
    }
    async fn tool_turn_outcome(&self, outcome: ToolLoop) -> Option<TurnOutcome> {
        use crate::session::commands::CancellationContext;
        use crate::session::events::CancellationCategory;
        match outcome {
            ToolLoop::PermissionReject { tool_name, reason } => Some(TurnOutcome::Cancelled {
                category: Some(CancellationCategory::PermissionRejected),
                context: Some(CancellationContext {
                    tool_name: Some(tool_name),
                    reason: Some(reason),
                    ..Default::default()
                }),
            }),
            ToolLoop::HookStop { hook_name, reason } => {
                let reason = reason.unwrap_or_else(|| "continue: false".to_owned());
                self.send_hook_annotation(&format!(
                    "\u{26a0} Hook `{hook_name}` stopped the agent: {reason}"
                ))
                .await;
                Some(TurnOutcome::Cancelled {
                    category: Some(CancellationCategory::HookDenied),
                    context: Some(CancellationContext {
                        hook_name: Some(hook_name),
                        reason: Some(reason),
                        ..Default::default()
                    }),
                })
            }
            ToolLoop::Cancelled => Some(TurnOutcome::Cancelled {
                category: Some(CancellationCategory::PermissionCancelled),
                context: None,
            }),
            ToolLoop::FollowupMessage(message) => {
                self.add_followup_message_as_user_turn(&message).await;
                None
            }
            ToolLoop::Continue
            | ToolLoop::HookDenied { .. }
            | ToolLoop::NonExistingTool
            | ToolLoop::ToolParsingError => None,
        }
    }

    async fn drain_turn_interjections(&self, promote: bool) -> Result<bool, TurnOutcome> {
        let drained = if promote {
            self.drain_interjections_at_safe_point().await
        } else {
            self.drain_pending_interjections().await
        };
        match drained {
            Ok(delivered) => Ok(delivered),
            Err(outcome) => match self.tool_turn_outcome(outcome).await {
                Some(stop) => Err(stop),
                None => Ok(true),
            },
        }
    }

    /// Shared turn-completion bookkeeping (plan cleanup, signals snapshot +
    /// persistence, BigQuery turn delta, feedback prompt). Runs identically for
    /// the native and StructuredOutput-tool completion paths. Returns the
    /// turn-end snapshot for `TurnOutcome::Completed`.
    async fn finalize_turn_bookkeeping(
        &self,
        req_id: &str,
        conv_turn_start: std::time::Instant,
        turn_span_totals: &TurnSpanTotals,
        model_fingerprint: Option<String>,
    ) -> Option<TurnDeltaSnapshot> {
        self.emit_turn_end_plan_cleanup().await;
        self.signals_handle().record_turn_complete();
        let mut snapshot = self.signals_handle().take_turn_end_snapshot().await;
        if let Some(snap) = snapshot.as_mut() {
            self.apply_prompt_modes_to_snapshot(snap);
            snap.turn_input_tokens = turn_span_totals.input_tokens.max(0) as u64;
            snap.turn_output_tokens = turn_span_totals.output_tokens.max(0) as u64;
            snap.turn_cached_input_tokens = turn_span_totals.cache_read_tokens.max(0) as u64;
            for pr in &snap.delta.prs_created_this_turn {
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::PrCreated {
                    source: pr.source,
                    had_commit_in_session: pr.had_commit_in_session,
                });
            }
        }
        if let Some(snap) = snapshot.as_ref() {
            let _ = self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::Signals(snap.current.clone()));
        }
        self.feedback_manager
            .send_turn_delta_with_snapshot(
                snapshot.clone(),
                Some(req_id.to_string()),
                Some(conv_turn_start.elapsed().as_millis() as i64),
                Some("completed".to_string()),
                model_fingerprint,
            )
            .await;
        if let Some(request) = self
            .feedback_manager
            .maybe_request_feedback(Some(req_id.to_string()))
            .await
        {
            self.send_feedback_notification(request).await;
        }
        snapshot
    }
    #[tracing::instrument(
        name = "session.process_conversation_turn",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            model_id,
            turn_tool_count,
            turn_model_calls,
            input_tokens = tracing::field::Empty,
            output_tokens = tracing::field::Empty,
            cache_read_tokens = tracing::field::Empty,
            stop_reason = tracing::field::Empty,
            response.has_tool_call = tracing::field::Empty,
            last_sample.stop_reason = tracing::field::Empty,
            last_sample.has_tool_call = tracing::field::Empty,
            last_sample.output_tokens = tracing::field::Empty,
            request_id = tracing::field::Empty,
            ttft_ms = tracing::field::Empty,
            mcp_server.name = tracing::field::Empty,
            mcp_tool.name = tracing::field::Empty,
            agent.name = tracing::field::Empty,
            skill.name = tracing::field::Empty,
            query_source = tracing::field::Empty,
            effort = tracing::field::Empty,
            attempt = tracing::field::Empty,
            parent_agent_id = tracing::field::Empty,
        )
    )]
    async fn process_conversation_turn(
        self: &Arc<Self>,
        req_id: &str,
        trace_gcs_config: Option<crate::session::repo_changes::TraceExportConfig>,
        artifact_tracker: Option<&crate::upload::manifest::ArtifactTracker>,
        json_schema: Option<serde_json::Value>,
        salvage: &mut super::length_salvage::LengthSalvage,
        step: &mut ModelStep,
    ) -> Result<TurnOutcome, acp::Error> {
        let execution = crate::session::execution_state::Execution::for_prompt(
            &self.session_info.id.to_string(),
            req_id,
        );
        let mut memory_conversation = self.chat_state_handle.get_conversation().await;
        if crate::session::helpers::memory_context::invalidate_stale_memory_context(
            &mut memory_conversation,
            self.memory.storage().as_ref(),
        ) {
            self.chat_state_handle
                .replace_conversation(memory_conversation);
            self.note_history_not_rewritten("refreshing the memory context")
                .await;
        }
        let conv_turn_start = std::time::Instant::now();
        let conv_turn_clock = DualClock::now();
        self.maybe_refresh_model_metadata_on_resume().await;
        self.apply_supported_context_window_selection().await;
        self.maybe_compact_on_model_switch().await?;
        self.chat_state_handle
            .record_turn_start(chrono::Utc::now().timestamp_millis());
        {
            let span = tracing::Span::current();
            if self.browser_mode_on() {
                span.record("agent.name", "browser-use");
            } else if let Some(agent) = self.active_agent_type.lock().clone() {
                span.record("agent.name", agent.as_str());
            }
            if let Some(skill) = self.active_skill.lock().clone() {
                span.record("skill.name", skill.as_str());
            }
            span.record(
                "query_source",
                if self.startup_hints.is_subagent {
                    "subagent"
                } else {
                    "main"
                },
            );
            if let Some(parent) = self.startup_hints.parent_session_id.as_deref() {
                span.record("parent_agent_id", parent);
            }
        }
        let sampling_config = self.chat_state_handle.get_sampling_config().await;
        if let Some(cfg) = sampling_config.as_ref() {
            let span = tracing::Span::current();
            span.record("model_id", cfg.model.as_str());
            if let Some(effort) = cfg.reasoning_effort {
                span.record("effort", effort.as_str());
            }
        }
        let mut prompt_timing = Some(crate::session::prompt_timing::PromptTiming::start());
        let tool_prep_start = std::time::Instant::now();
        let (tool_definitions, mcp_wait_ms) = self.prepare_tool_definitions_timed().await;
        let total_prep_ms = tool_prep_start.elapsed().as_millis() as u64;
        // After the tool-definition wait, so a Blocking turn has already waited out the handshakes it would
        // otherwise announce as "connecting"; a Progressive turn still hears about the ones that are not up yet.
        self.maybe_inject_mcp_connecting_reminder().await;
        self.maybe_inject_mcp_reminder().await;
        if let Some(ref mut pt) = prompt_timing {
            pt.record_tool_prep(mcp_wait_ms, total_prep_ms);
        }
        fuigo_telemetry::unified_log::info(
            "shell.turn.tool_prep_done",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "tool_count": tool_definitions.len(),
                "mcp_wait_ms": mcp_wait_ms,
                "total_prep_ms": total_prep_ms,
                "elapsed_since_turn_start_ms": conv_turn_start.elapsed().as_millis() as u64,
            })),
        );
        if let Some(ref gcs_config) = trace_gcs_config {
            let gcs_cfg = gcs_config.clone();
            let tool_defs = tool_definitions.clone();
            let manifest_clone = artifact_tracker.cloned();
            let auth_manager = self.auth_manager.clone();
            tokio::spawn(async move {
                crate::upload::trace::upload_tool_definitions(
                    gcs_cfg,
                    auth_manager,
                    &tool_defs,
                    manifest_clone.as_ref(),
                )
                .await;
            });
        }
        self.record_turn_model().await;
        let mut metrics_drop_guard = TurnMetrics::new();
        let mut turn_tools_called: Vec<String> = Vec::new();
        let mut tool_turn_count: usize = 1;
        let mut memory_recall_rounds: usize = 0;
        let mut loop_index: u32 = 0;
        let mut identical_tool_calls = IdenticalToolCallRun::default();
        let mut todo_gate_fires: u32 = 0;
        let mut length_salvage_streak = LengthSalvageStreak::default();
        // 26-4/26-5: one flag read per turn; with the feature off nothing of the packet runs.
        let peer_turn_bookkeeping = crate::session::peer_message::peer_messaging_enabled();
        let mut auth_retry_schedule = AuthRetrySchedule::new();
        let mut rate_limit_waits = self.rate_limit_wait_budget(
            sampling_config
                .as_ref()
                .and_then(|config| config.rate_limit_retry_threshold),
        );
        let mut transient_retry_attempts: u32 = 0;
        // The sampler's own budget, resolved as it does. A configured zero turns the sampler's resends off and leaves the
        // turn loop's own resubmits (3 per step) as the only repeats, so it sets no cap here
        let send_cap = *step.send_cap.get_or_insert_with(|| {
            let configured = sampling_config
                .as_ref()
                .and_then(|config| config.max_retries)
                .unwrap_or(self.max_retries);
            match configured {
                0 => u32::MAX,
                cap => fuigo_sampler::resolve_max_retries(Some(cap)),
            }
        });
        let transient_retry_enabled =
            self.transient_retry_enabled && !self.attach_non_interactive.get();
        let mut turn_span_totals = TurnSpanTotals::default();
        let mut model_fingerprint: Option<String> = None;
        let mut structured_output_retries: u32 = 0;
        let mut media_gen_resamples: u32 = 0;
        let structured_output_validator = match json_schema.as_ref() {
            Some(schema) => {
                Some(crate::session::output_schema::compile_output_schema(schema).await)
            }
            None => None,
        };
        let schema_ok = matches!(structured_output_validator, Some(Ok(_)));
        let native_backend = if json_schema.is_some() {
            match self.chat_state_handle.get_sampling_config().await {
                Some(c) => c.api_backend.supports_native_schema(),
                None => {
                    tracing::warn!(
                        "structured output: no sampling config; using StructuredOutput tool"
                    );
                    false
                }
            }
        } else {
            false
        };
        let structured_output_native = schema_ok && native_backend;
        let structured_output_tool = schema_ok && !native_backend;
        if structured_output_tool {
            self.push_system_reminder(
                "A response schema is required. After any tool use, call the \
                 `StructuredOutput` tool exactly once with your final answer as its \
                 arguments; do not return the answer as text.",
            );
        }
        loop {
            self.emit_event(crate::session::events::Event::LoopStarted { loop_index });
            loop_index += 1;
            if identical_tool_calls.run_len >= identical_tool_calls.hard_stop_threshold() {
                let run_len = identical_tool_calls.run_len;
                let tool_name = identical_tool_calls.tool_name.clone();
                let true_noop = identical_tool_calls.is_true_noop_run;
                let problematically_repeating = identical_tool_calls.is_problematically_repeating();
                tracing::warn!(
                    session_id = %self.session_info.id,
                    tool_name = %tool_name,
                    run_len,
                    true_noop,
                    "action stationarity: ending turn after repeated identical tool calls"
                );
                fuigo_telemetry::unified_log::warn(
                    "shell.turn.action_stationarity_stop",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "loop_index": loop_index,
                        "tool_name": tool_name,
                        "run_len": run_len,
                        "true_noop": true_noop,
                        "problematically_repeating": problematically_repeating,
                    })),
                );
                fuigo_telemetry::session_ctx::log_event(
                    fuigo_telemetry::events::ActionStationarityStop {
                        true_noop,
                        problematically_repeating,
                        run_len,
                        tool_name: tool_name.clone(),
                    },
                );
                let snapshot = self
                    .finalize_turn_bookkeeping(
                        req_id,
                        conv_turn_start,
                        &turn_span_totals,
                        model_fingerprint.clone(),
                    )
                    .await;
                return Ok(TurnOutcome::StationarityEnded {
                    snapshot: Box::new(snapshot),
                });
            }
            if identical_tool_calls.take_nudge() {
                let run_len = identical_tool_calls.run_len;
                let tool_name = identical_tool_calls.tool_name.clone();
                let problematically_repeating = identical_tool_calls.is_problematically_repeating();
                tracing::warn!(
                    session_id = %self.session_info.id,
                    tool_name = %tool_name,
                    run_len,
                    "action stationarity: nudging model to break repeated identical tool calls"
                );
                fuigo_telemetry::unified_log::warn(
                    "shell.turn.action_stationarity_nudge",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "loop_index": loop_index,
                        "tool_name": tool_name,
                        "run_len": run_len,
                        "problematically_repeating": problematically_repeating,
                    })),
                );
                fuigo_telemetry::session_ctx::log_event(
                    fuigo_telemetry::events::ActionStationarityNudge {
                        problematically_repeating,
                        run_len,
                        tool_name: tool_name.clone(),
                    },
                );
                let reminder = self
                    .tool_bridge_handle()
                    .render_prompt(
                        ACTION_STATIONARITY_NUDGE_TEMPLATE,
                        &serde_json::json!({
                            "tool_name": tool_name,
                            "run_len": run_len,
                        }),
                    )
                    .await
                    .unwrap_or_else(|| ACTION_STATIONARITY_NUDGE_TEMPLATE.to_string());
                self.push_system_reminder(&reminder);
            }
            if !salvage.awaiting_continuation() {
                if let Err(stop) = self.drain_turn_interjections(true).await {
                    return Ok(stop);
                }
                self.flush_pending_skill_reminders().await;
                self.inject_pending_monitor_events().await;
            }
            let memory_reminder = self.first_turn_memory_reminder().await;
            if memory_reminder.is_some() {
                self.memory
                    .injection_count
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::info!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    "MEMORY_INJECT: first-turn memory context injected"
                );
            }
            if !salvage.awaiting_continuation() {
                self.maybe_inject_mcp_reminder().await;
            }
            // A parked iteration (credential-less 401, recovery failed transiently) must not drive refreshes or
            // side calls that 401 on their own: prefire pass-1 and the pre-sampling compact would each send credential-less,
            // and a compact 401 aborts the very turn the park keeps alive.
            let turn_parked = if self.uncharged_401_park_enabled && auth_retry_schedule.is_parked()
            {
                TurnParkState::Parked
            } else {
                TurnParkState::Fresh
            };
            let pressure = if self.tool_context.task_output_token_budget.is_none()
                && !turn_parked.is_parked()
            {
                self.refresh_token_if_expired().await;
                self.compaction_pressure().await
            } else {
                None
            };
            let trigger = if let Some((settings, estimated)) = pressure {
                if self.two_pass_active()
                    && StepSends::summary_room() > 1
                    && !self.compaction.prefire.has_cache()
                    && self.should_prefire(&settings, estimated)
                    && self.compaction.prefire.try_begin()
                {
                    let actor = Arc::clone(self);
                    let settings = settings.clone();
                    // A late first pass must still leave the second pass and the answer.
                    let step = StepSends::background(2);
                    let handle = tokio::task::spawn_local(step.scope(async move {
                        actor
                            .run_prefire_pass1(&settings, actor.compaction.tool_choice, false)
                            .await;
                    }));
                    self.compaction.prefire.set_handle(handle);
                }
                if salvage.awaiting_continuation() {
                    None
                } else {
                    self.check_compaction_trigger(settings, estimated).await
                }
            } else {
                None
            };
            if let Some(attempt) = trigger {
                if let Err(e) = self.run_auto_compaction(attempt, false).await {
                    tracing::error!(
                        error = %crate::sampling::error::acp_error_text(&e),
                        "Pre-sampling auto-compaction failed"
                    );
                    if self.is_terminal_prompt_refusal(&e) {
                        return Err(e);
                    }
                    if Self::is_auth_compact_error(&e) {
                        return Err(self.surface_compact_auth_failure(e).await);
                    }
                }
                // This path samples without looping back through the normal interjection drain.
                if let Err(stop) = self.drain_turn_interjections(false).await {
                    return Ok(stop);
                }
            }
            self.hook_agent_context_fits().await?;
            let backend_search_active = self.backend_search_active();
            tracing::debug!(
                backend_search_active,
                "backend_search: turn tool resolution"
            );
            let mut effective_tools: Vec<ToolSpec> = self.main_turn_tool_specs(&tool_definitions);
            if let Some(screen) = self.local_screen() {
                screen.offer(&mut effective_tools);
            }
            let recall_only_tools = effective_tools.iter().all(|tool| {
                matches!(tool.name.as_str(), "search_tool" | "use_tool")
                    || matches!(
                        self.agent.borrow().tool_bridge().tool_kind(&tool.name),
                        Some(ToolKind::MemorySearch | ToolKind::MemoryGet)
                    )
            });
            let final_model_slot = fuigo_sampler::execution_budget::process_budget()
                .ok()
                .flatten()
                .and_then(|budget| budget.remaining_calls())
                == Some(1);
            let finalize_recall = (memory_recall_rounds > 0 && final_model_slot)
                || should_finalize_memory_recall(
                    memory_recall_rounds,
                    tool_turn_count,
                    self.max_turns,
                    recall_only_tools,
                );
            let finalize_execution = if let Some(execution) = &execution {
                let state = execution.snapshot().await.map_err(|_| {
                    crate::acp_error::session_storage("Execution state unavailable")
                })?;
                // The goal panel follows the spend round by round instead of jumping at the turn's end. Not logged: the
                // turn's end writes the total.
                let goal_id = self
                    .goal_tracker
                    .lock()
                    .snapshot()
                    .map(|goal| goal.goal_id.clone());
                if goal_id.is_some_and(|goal_id| {
                    execution.is_goal_record(&self.session_info.id.to_string(), &goal_id)
                        && self.raise_goal_spend(&goal_id, state.total_tokens)
                }) {
                    let current_tokens = self.chat_state_handle.get_total_tokens().await as i64;
                    let (tokens_used, finished_marginal) = self.goal_tokens(current_tokens);
                    self.goal_notify_sender().emit_goal_updated_ephemeral(
                        &mut self.goal_tracker.lock(),
                        tokens_used,
                        finished_marginal,
                    );
                }
                if state.phase == crate::session::execution_state::Phase::Terminal
                    || state.completion_admitted
                {
                    let receipt = execution.terminal(false).await.map_err(|_| {
                        crate::acp_error::session_storage("Execution terminal receipt unavailable")
                    })?;
                    // P144: a continuation (a Stop hook, the goal loop) after the budget's reserved
                    // final answer ends here; that budget ended the run, so it is its typed denial too.
                    return Err(
                        match crate::session::execution_state::budget_finalization_denial(&state) {
                            Some(denial) if receipt.partial => {
                                crate::acp_error::execution_receipt_denial_error(&receipt, &denial)
                            }
                            _ => crate::acp_error::execution_receipt_error(&receipt),
                        },
                    );
                }
                // `--max-turns` is deliberately NOT one of these. Every bound listed here is an
                // internal budget (call, deadline, token, durable tool-round), and finalizing on
                // one produces a receipt marked `partial`, which `handle_turn_input` turns into an
                // `-32603` carrying that receipt. `--max-turns` is a user-facing flag with a stop
                // of its own - the end-of-round `next_turn > limit` below returns
                // `TurnOutcome::MaxTurnsReached`, which headless reports as `error_max_turns` via
                // `MAX_TURNS_REACHED_CATEGORY`. Finalizing on it (added in `a7a17ff`) took the
                // last round away from the user AND made that documented stop unreachable: the
                // reserved slot ended the run either as `-32603` + partial receipt (model answered)
                // or as `-32603 Tool call rejected during finalization` (model acted). The durable
                // `max_tool_rounds` mirror still bounds the rounds, so nothing is unbounded here.
                //
                // One path is deliberately excluded from that: `should_finalize_memory_recall`
                // (`6b345f5`, in `finalize_recall` above) still reserves round N as the answer slot
                // when round N-1 was memory-recall-only, so recall finishes inside the budget. That
                // is a recall finalization, whose receipt is not `partial`, so the model answering
                // there is an ordinary completion; but a model that calls a tool in that slot on a
                // backend that keeps the tool list constant (the OpenAI-Responses profile) is still
                // rejected with `Tool call rejected during finalization`. `MaxTurnsReached` is not
                // reached on that path; it is bounded, pre-existing and unchanged here.
                let finalizing = state.phase == crate::session::execution_state::Phase::Finalizing
                    || state.calls >= state.max_calls.saturating_sub(1)
                    || state
                        .max_tool_rounds
                        .is_some_and(|limit| state.tool_rounds >= limit)
                    || state
                        .limits
                        .total
                        .is_some_and(|limit| state.total_tokens >= limit)
                    || state
                        .limits
                        .output
                        .is_some_and(|limit| state.output_tokens >= limit)
                    || (state.unknown_usage
                        && (state.limits.total.is_some() || state.limits.output.is_some()))
                    || fuigo_sampler::execution_budget::process_budget()
                        .ok()
                        .flatten()
                        .is_some_and(|b| b.working_capacity_exhausted());
                if finalizing || finalize_recall {
                    let finalized = if finalize_recall && !finalizing {
                        execution.finalize_recall().await
                    } else {
                        execution.finalize().await
                    };
                    finalized.map_err(|_| {
                        crate::acp_error::session_storage("Execution finalization not durable")
                    })?;
                }
                finalizing
            } else {
                false
            };
            let finalize_response = finalize_recall || finalize_execution;
            let recall_exhausted = memory_recall_rounds >= 2;
            // OpenAI Responses profile: the advertised tool list never changes within a session, because every edit to
            // `tools` invalidates the whole server-side prompt cache (keep `tools` constant, steer with `tool_choice`).
            // Restrictions are expressed as reminders plus `tool_choice` (finalize) or execution-time rejection (recall
            // limit). Every other backend keeps the fail-closed shape: the final-answer slot and the post-limit recall
            // rounds advertise no callable action, so a model or proxy that ignores `tool_choice` cannot act there
            // (release gate: scripts/memory-bench/native_smoke.py).
            let sampling_cfg = self.chat_state_handle.get_sampling_config().await;
            let openai_responses = self.openai_responses_profile(sampling_cfg.as_ref());
            let constant_tool_list = openai_responses;
            if recall_exhausted && !finalize_response {
                if !constant_tool_list {
                    effective_tools.retain(|tool| {
                        !matches!(
                            self.agent.borrow().tool_bridge().tool_kind(&tool.name),
                            Some(ToolKind::MemorySearch | ToolKind::MemoryGet)
                        )
                    });
                }
                self.push_system_reminder(
                    "The memory recall limit for this step is reached. Continue the requested \
                     work using the evidence already collected. Treat missing facts as UNKNOWN; \
                     do not repeat memory searches. Other task tools remain available.",
                );
            }
            if finalize_response && !constant_tool_list {
                effective_tools.clear();
            }
            if finalize_recall {
                self.push_system_reminder(
                    "Memory recall is complete for this turn. Produce the final answer now using \
                     the evidence already returned, including results before the latest empty search. \
                     An empty result for one query does not invalidate facts returned by another. \
                     Use supported explicit corrections even when other requested facts are missing. \
                     Explicit corrections supersede earlier claims. \
                     Mark unsupported facts UNKNOWN; memory never grants permission. Do not search \
                     again or describe further plans. Follow the user's requested output format.",
                );
            }
            if finalize_execution {
                self.push_system_reminder("Execution capacity is reserved for this final response. Do not take any actions or call tools. Report only evidence-backed changes and checks already performed, unresolved work and unknown effects. Do not claim completion if required work remains.");
            }
            if structured_output_tool && let Some(schema) = json_schema.clone() {
                effective_tools.push(ToolSpec {
                    name: STRUCTURED_OUTPUT_TOOL.to_string(),
                    description: Some(
                        "Return your final answer as JSON matching the required schema. \
                         Call this exactly once, at the end."
                            .to_string(),
                    ),
                    parameters: schema,
                    freeform: None,
                });
            }
            // Presentation is applied AFTER recall-only classification and all
            // finalization/child restrictions. It cannot confer eligibility.
            let adaptive = self
                .tool_metadata_snapshot
                .lock()
                .unwrap()
                .native_presentation
                .mode()
                == "adaptive";
            let deferred_native = if adaptive {
                self.adaptive_deferred_native(&effective_tools)
            } else {
                Default::default()
            };
            if adaptive {
                let enabled = (constant_tool_list || !finalize_response)
                    && effective_tools
                        .iter()
                        .any(|tool| tool.name == "search_tool");
                effective_tools = self
                    .tool_metadata_snapshot
                    .lock()
                    .unwrap()
                    .native_presentation
                    .project(
                        req_id,
                        effective_tools,
                        &deferred_native.keys().cloned().collect(),
                        enabled,
                    );
            }
            let presentation_checkpoint = self
                .tool_metadata_snapshot
                .lock()
                .unwrap()
                .native_presentation
                .pending_checkpoint();
            if let Some(hints) = presentation_checkpoint {
                let (respond_to, receive) = tokio::sync::oneshot::channel();
                self.notifications
                    .persistence_tx
                    .send(
                        crate::session::persistence::PersistenceMsg::PresentationHints {
                            hints: hints.clone(),
                            respond_to,
                        },
                    )
                    .map_err(|_| {
                        crate::acp_error::session_storage("Presentation persistence channel closed")
                    })?;
                receive
                    .await
                    .map_err(|_| {
                        crate::acp_error::session_storage(
                            "Presentation persistence acknowledgment lost",
                        )
                    })?
                    .map_err(|error| {
                        crate::acp_error::session_storage(format!(
                            "Presentation persistence failed: {error}"
                        ))
                    })?;
                self.tool_metadata_snapshot
                    .lock()
                    .unwrap()
                    .native_presentation
                    .checkpoint_saved(hints);
            }
            // OpenAI-family models on the Responses backend get the request profile Codex uses: freeform
            // `apply_patch` (a grammar-constrained `custom` tool, no JSON escaping of the patch), `text.verbosity: low`
            // Both are part of the cached prefix / constant per session, so they are decided once per request from the model
            if openai_responses {
                mark_freeform_apply_patch(&mut effective_tools);
            }
            let advertised_native: std::collections::BTreeSet<String> =
                effective_tools.iter().map(|t| t.name.clone()).collect();
            // Cache-aligned side calls replay exactly this list (see `side_call_tool_specs`)
            *self.last_sent_tool_specs.borrow_mut() = Some(effective_tools.clone());
            let build_req_start = std::time::Instant::now();
            let request = self
                .chat_state_handle
                .build_request(
                    effective_tools,
                    memory_reminder,
                    self.memory.is_enabled(),
                    trace_gcs_config
                        .clone()
                        .map(|cfg| -> Box<dyn crate::sampling::TraceContext> {
                            Box::new(crate::sampling::ConversationRequestTrace {
                                gcs_config: cfg,
                                artifact_tracker: artifact_tracker.cloned(),
                            })
                        }),
                    self.session_info.id.to_string(),
                    req_id.to_owned(),
                )
                .await
                .expect("chat state actor should be alive");
            fuigo_telemetry::unified_log::debug(
                "shell.turn.build_request_done",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "build_request_ms": build_req_start.elapsed().as_millis() as u64,
                    "loop_index": loop_index,
                })),
            );
            let mut request = request;
            self.apply_effective_head(&mut request.items);
            if let Some(screen) = self.local_screen() {
                screen.prepare_request(&mut request);
            }
            let sent_model = request.model.clone();
            let sent_estimate =
                fuigo_chat_state::estimate_request_tokens(&request.items, &request.tools);
            request.input_estimate_and_window = sampling_cfg.as_ref().and_then(|cfg| {
                let window = cfg.context_window.get();
                self.models_manager
                    .flux_trims(&cfg.base_url, sent_model.as_deref()?, window)
                    .map(|_| (sent_estimate, window))
            });
            // This submission takes over every attempt the sampler abandoned on this turn:
            // a shell-level resubmit (transient retry, auth refresh, rate-limit wait) continues
            // the same logical call, so those attempts are finished work, not unresolved work.
            // Without this the terminal receipt is partial and a recovered turn fails with -32603.
            if let Some(execution) = execution.as_ref()
                && execution.supersede_pending_attempts().await.is_err()
            {
                fuigo_telemetry::unified_log::warn(
                    "shell.turn.superseded_attempts_not_durable",
                    Some(self.session_info.id.0.as_ref()),
                    None,
                );
            }
            // Per-request admission: it records THIS request's token-budget refusal, which is what
            // `handle_sampling_failure` reports if this request fails (Contract D.4).
            // P121 (K8): what this request's input is, so an Esc that leaves it unreported is charged at
            // least that much.
            if let Some(execution) = execution.as_ref() {
                execution.note_request_context(fuigo_chat_state::estimate_conversation_tokens(
                    &request.items,
                ));
            }
            request.execution_admission = execution.as_ref().map(|e| {
                e.begin_turn_request()
                    as std::sync::Arc<dyn fuigo_sampling_types::ExecutionAdmission>
            });
            if finalize_response {
                request.purpose = fuigo_sampling_types::RequestPurpose::Completion;
            }
            request.x_fuigo_session_id = Some(self.session_info.id.to_string());
            request.x_fuigo_turn_idx =
                Some(self.chat_state_handle.get_prompt_index().await.to_string());
            request.x_fuigo_agent_id = Some(fuigo_telemetry::id::agent_id());
            request.x_fuigo_transient_retry =
                (transient_retry_attempts > 0).then(|| transient_retry_attempts.to_string());
            request.text_verbosity =
                openai_responses.then_some(fuigo_sampling_types::TextVerbosity::Low);
            // A reasoning summary is display-only: a non-interactive attachment (`fuigo -p`, SDK) never shows it
            request.suppress_reasoning_summary = self.attach_non_interactive.get();
            request.extended_overload_window = !self.attach_non_interactive.get()
                && !self.startup_hints.is_subagent
                && !self.refusal_prompt.lock().unwrap().retry_limit_set;
            if request.x_fuigo_deployment_id.is_none() {
                request.x_fuigo_deployment_id = crate::managed_config::resolve_deployment_id(
                    crate::managed_config::resolve_deployment_key().as_deref(),
                );
            }
            if structured_output_native {
                request.json_schema = json_schema.clone();
            }
            // Constant tool list: hosted tools (including the programmatic-tool-calling runtime) are part of `tools`
            // too, so they stay on the finalize call and `tool_choice` closes the final-answer slot. Other backends
            // strip them with the client tools.
            request.hosted_tools = if finalize_response && !constant_tool_list {
                vec![]
            } else {
                self.hosted_tools_for_agent_turn()
            };
            if finalize_response {
                // Constant tool list: the final slot either produces the structured answer through its tool or calls
                // nothing at all. Other backends advertise no action tool here, and a `tool_choice` without `tools`
                // is rejected by chat-completions providers, so the choice is left open as before.
                request.tool_choice = if constant_tool_list {
                    Some(if structured_output_tool && json_schema.is_some() {
                        fuigo_sampling_types::ConversationToolChoice::Function(
                            STRUCTURED_OUTPUT_TOOL.to_string(),
                        )
                    } else {
                        fuigo_sampling_types::ConversationToolChoice::None
                    })
                } else {
                    None
                };
            }
            // A workflow child's spent output grant is the same budget denial (Contract D.4).
            request.max_output_tokens = self
                .tool_context
                .clamp_task_model_request(request.max_output_tokens)
                .map_err(
                    |message| match self.tool_context.task_output_budget_denial() {
                        Some(denial) => denial.to_acp_error(),
                        None => crate::acp_error::internal_error(message),
                    },
                )?;
            if let Some(execution) = &execution {
                let state = execution.snapshot().await.map_err(|_| {
                    crate::acp_error::session_storage("Execution token state unavailable")
                })?;
                request.extended_overload_window &= state.max_calls == u64::MAX
                    && state.deadline_ms.is_none()
                    && state.max_tool_rounds.is_none()
                    && state.limits.total.is_none()
                    && state.limits.output.is_none();
                if let Some(limit) = state.limits.output {
                    let remaining = u32::try_from(limit.saturating_sub(state.output_tokens))
                        .unwrap_or(u32::MAX);
                    // Contract D.4: the same guard `admit_attempt` applies, caught one step earlier,
                    // so it reports as the same denial rather than a second, untyped shape.
                    if remaining == 0 {
                        return Err(crate::session::execution_state::token_budget_denial(&state)
                            .map_or_else(
                                || {
                                    crate::acp_error::execution_incomplete(
                                        "Execution output-token budget exhausted",
                                    )
                                },
                                |denial| denial.to_acp_error(),
                            ));
                    }
                    request.max_output_tokens = Some(
                        request
                            .max_output_tokens
                            .map_or(remaining, |configured| configured.min(remaining)),
                    );
                }
            }
            if self.is_hook_agent() {
                let cap = super::hook_dispatch::MODEL_HOOK_MAX_OUTPUT_TOKENS;
                request.max_output_tokens =
                    Some(request.max_output_tokens.map_or(cap, |own| own.min(cap)));
            }
            if salvage.enabled() {
                request.length_policy = fuigo_sampling_types::LengthPolicy::CompletePartial;
            }
            self.emit_event(crate::session::events::Event::PhaseChanged {
                phase: crate::session::events::Phase::WaitingForModel,
            });
            self.observability_bridge
                .emit(
                    fuigo_tool_protocol::session_event::SessionEvent::PhaseChanged {
                        phase: fuigo_tool_protocol::session_event::SessionPhase::Sampling,
                    },
                )
                .await;
            fuigo_telemetry::unified_log::info(
                "shell.turn.inference_start",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "loop_index": loop_index,
                    "elapsed_since_turn_start_ms": conv_turn_start.elapsed().as_millis() as u64,
                    // Nonzero means this submission is a transient resubmit
                    "transient_retry_attempts": transient_retry_attempts,
                })),
            );
            let model_timer = std::time::Instant::now();
            let (response, latency) = match self
                .run_turn_via_sampler(
                    request.clone(),
                    &mut rate_limit_waits,
                    TransientRetryState {
                        step_attempts: transient_retry_attempts,
                        prompt_attempts: self.transient_retries_prompt_total.get(),
                        episode_start: self.transient_episode_start.get(),
                        enabled: transient_retry_enabled,
                        sends_used: step.output.sends(),
                        output_retries: Arc::clone(&step.output),
                        send_cap,
                        first_send_at: Some(
                            *step
                                .first_send_at
                                .get_or_insert_with(tokio::time::Instant::now),
                        ),
                    },
                    salvage.awaiting_continuation(),
                    turn_parked,
                )
                .await
            {
                Ok(SamplerTurnOutcome::Response(mut r, latency)) => {
                    step.output.note_sends(latency.attempts);
                    if self.is_hook_agent() {
                        if let Some(assistant) = r.assistant_mut()
                            && let std::borrow::Cow::Owned(text) =
                                fuigo_telemetry::sent_credentials::scrub(&assistant.content)
                        {
                            assistant.content = text.into();
                            // Responses replay slots also hold the original message text.
                            assistant.output_order = None;
                        }
                        if let Some(message) = &mut r.stop_message {
                            fuigo_telemetry::sent_credentials::scrub_in_place(message);
                        }
                    }
                    self.compaction.overflow_compactions_since_response.set(0);
                    salvage.response_arrived();
                    (r, latency)
                }
                Err(error) => {
                    if salvage.awaiting_continuation()
                        && crate::sampling::error::is_max_tokens_turn_error(&error)
                    {
                        salvage.response_arrived();
                        fuigo_telemetry::unified_log::warn(
                            "shell.turn.length_empty_continuation",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "continue_attempts": salvage.continues(),
                                "continue_budget": salvage.budget(),
                                "cause": error
                                    .data
                                    .as_ref()
                                    .and_then(|d| {
                                        d.get(crate::sampling::error::SALVAGE_CAUSE_KEY)
                                    })
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(crate::sampling::error::SALVAGE_CAUSE_EMPTY),
                            })),
                        );
                        match self.drain_turn_interjections(true).await {
                            Err(stop) => return Ok(stop),
                            Ok(false) => {}
                            Ok(true) => {
                                step.next();
                                salvage.round_boundary();
                                tracing::info!(
                                    "Drained interjection(s) after an empty continuation; continuing"
                                );
                                continue;
                            }
                        }
                        self.chat_state_handle.pop_stranded_continue_reminder();
                        let structured_output = match structured_output_validator.as_ref() {
                            Some(validator) => self
                                .chat_state_handle
                                .get_trailing_assistant_report()
                                .await
                                .map(|text| validate_structured_output(validator, &text)),
                            None => None,
                        };
                        let snapshot = self
                            .finalize_turn_bookkeeping(
                                req_id,
                                conv_turn_start,
                                &turn_span_totals,
                                model_fingerprint.clone(),
                            )
                            .await;
                        return Ok(TurnOutcome::Completed {
                            snapshot: Box::new(snapshot),
                            tools_called: turn_tools_called,
                            structured_output,
                            stop: CompletedStop::MaxTokens,
                        });
                    }
                    salvage.response_arrived();
                    salvage.step_boundary();
                    self.tool_context.fail_task_output_usage_closed();
                    return Err(error);
                }
                Ok(SamplerTurnOutcome::RetryTransient {
                    kind,
                    status_code,
                    upstream,
                    delay,
                    ..
                }) => {
                    // A reply that showed output was no wait: the next request has its own window.
                    if self.unaccepted_output.request_had_output() {
                        step.first_send_at = None;
                    }
                    // A server error closes the charged incident but proves nothing about a missing credential:
                    // keep the park so the next credential-less 401 re-parks without a fresh recovery dispatch
                    if matches!(kind, fuigo_sampler::SamplingErrorKind::Api) {
                        auth_retry_schedule.reset_incident_keeping_park();
                    }
                    transient_retry_attempts += 1;
                    let prompt_total = self.transient_retries_prompt_total.get() + 1;
                    self.transient_retries_prompt_total.set(prompt_total);
                    if self.transient_episode_start.get().is_none() {
                        self.transient_episode_start
                            .set(Some(tokio::time::Instant::now()));
                    }
                    let mut display_max =
                        transient_display_ceiling(transient_retry_attempts, prompt_total);
                    if let Some(left) = step.output.remaining() {
                        display_max = display_max.min(transient_retry_attempts + left - 1);
                    }
                    fuigo_telemetry::unified_log::warn(
                        "shell.turn.transient_retry_backoff",
                        Some(self.session_info.id.0.as_ref()),
                        Some(serde_json::json!({
                            "loop_index": loop_index,
                            "kind": kind.as_str(),
                            "status_code": status_code,
                            "attempt": transient_retry_attempts,
                            "max_retries": display_max,
                            "delay_ms": delay.as_millis() as u64,
                        })),
                    );
                    let cause = match kind {
                        fuigo_sampler::SamplingErrorKind::IdleTimeout => "Response stalled",
                        fuigo_sampler::SamplingErrorKind::Http => "Connection problem",
                        _ => "Server error",
                    };
                    self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
                        crate::extensions::notification::RetryState::Retrying {
                            attempt: transient_retry_attempts,
                            max_retries: display_max,
                            reason: format!("{cause}; retrying request"),
                            error_type: Some(kind.as_str().to_string()),
                            upstream,
                            verdicts: None,
                            discard_emitted: false,
                            message_id: None,
                            stream_start_ms: None,
                        },
                    ))
                    .await;
                    sleep(delay).await;
                    continue;
                }
                Ok(SamplerTurnOutcome::CompactAndResubmit) => {
                    auth_retry_schedule.reset_on_success();
                    transient_retry_attempts = 0;
                    // The time a summary takes is not the provider's.
                    step.first_send_at = None;
                    continue;
                }
                Ok(SamplerTurnOutcome::RefreshAuthAndResubmit { credential, store }) => {
                    // The wait for a sign-in is not the provider's: the resend window starts again.
                    step.first_send_at = None;
                    if auth_retry_schedule.reset_if_incident_spans_suspend() {
                        tracing::info!("auth 401 retry: incident spanned a suspend; budget reset");
                        fuigo_telemetry::unified_log::info(
                            "shell.turn.auth_retry_reset_after_suspend",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({ "loop_index": loop_index })),
                        );
                    }
                    match auth_retry_schedule.on_recovered_401(credential) {
                        AuthRetryDecision::UnchargedResubmit { resubmit, delay } => {
                            tracing::warn!(
                                resubmit,
                                delay_ms = delay.as_millis() as u64,
                                "auth 401 retry: no credential was sent; resubmitting uncharged"
                            );
                            fuigo_telemetry::unified_log::warn(
                                "shell.turn.auth_resubmit_uncharged",
                                Some(self.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "loop_index": loop_index,
                                    "resubmit": resubmit,
                                    "max_resubmits": AuthRetrySchedule::MAX_UNCHARGED_RESUBMITS,
                                    "delay_ms": delay.as_millis() as u64,
                                })),
                            );
                            self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
                                crate::extensions::notification::RetryState::Retrying {
                                    attempt: resubmit,
                                    max_retries: AuthRetrySchedule::MAX_UNCHARGED_RESUBMITS,
                                    reason: "Re-authenticating after 401 (request carried no \
                                             credential); retrying request"
                                        .to_string(),
                                    error_type: None,
                                    upstream: fuigo_sampling_types::error::UpstreamError {
                                        http_status: Some(401),
                                        ..Default::default()
                                    },
                                    verdicts: None,
                                    discard_emitted: false,
                                    message_id: None,
                                    stream_start_ms: None,
                                },
                            ))
                            .await;
                            pace_uncharged_resubmit(
                                store,
                                self.auth_manager.as_deref(),
                                super::auth_retry::paced(delay),
                            )
                            .await;
                            continue;
                        }
                        AuthRetryDecision::Backoff { attempt, delay } => {
                            let delay_ms = delay.as_millis() as u64;
                            tracing::warn!(
                                attempt,
                                delay_ms,
                                "auth 401 retry: backing off before resubmit"
                            );
                            fuigo_telemetry::unified_log::warn(
                                "shell.turn.auth_retry_backoff",
                                Some(self.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "loop_index": loop_index,
                                    "attempt": attempt,
                                    "max_retries": AuthRetrySchedule::MAX_RETRIES,
                                    "delay_ms": delay_ms,
                                })),
                            );
                            self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
                                crate::extensions::notification::RetryState::Retrying {
                                    attempt,
                                    max_retries: AuthRetrySchedule::MAX_RETRIES,
                                    reason: "Re-authenticated after 401; retrying request"
                                        .to_string(),
                                    error_type: None,
                                    upstream: fuigo_sampling_types::error::UpstreamError {
                                        http_status: Some(401),
                                        ..Default::default()
                                    },
                                    verdicts: None,
                                    discard_emitted: false,
                                    message_id: None,
                                    stream_start_ms: None,
                                },
                            ))
                            .await;
                            sleep(super::auth_retry::paced(delay)).await;
                            continue;
                        }
                        decision @ (AuthRetryDecision::Exhausted
                        | AuthRetryDecision::RunawayGuard { .. }) => {
                            let (awake, wall, suspended) = conv_turn_clock.elapsed_split();
                            let duration_note = if suspended >= std::time::Duration::from_secs(1) {
                                format!(
                                    " Turn ran {} wall-clock, {} of it suspended.",
                                    human_duration(wall),
                                    human_duration(suspended)
                                )
                            } else {
                                format!(" Turn ran {} wall-clock.", human_duration(wall))
                            };
                            let (rejections, authenticated) = auth_retry_schedule.incident_counts();
                            let uncharged = auth_retry_schedule.uncharged_rejections();
                            let msg = match decision {
                                AuthRetryDecision::RunawayGuard { rejections } => {
                                    format!(
                                        "{rejections} requests were rejected (401) before a \
                                     credential could be sent, with no successful response \
                                     in between; stopping as a runaway guard.{duration_note}"
                                    )
                                }
                                _ if authenticated == rejections => {
                                    format!(
                                        "Auth recovery succeeded but {rejections} authenticated \
                                     inference requests were still rejected (401); giving up \
                                     after {} retries.{duration_note}",
                                        AuthRetrySchedule::MAX_RETRIES
                                    )
                                }
                                _ => {
                                    format!(
                                        "Auth retry budget exhausted after {rejections} \
                                     post-recovery 401s ({authenticated} provably carried a \
                                     credential).{duration_note}"
                                    )
                                }
                            };
                            tracing::error!(msg);
                            fuigo_telemetry::unified_log::error(
                                "shell.turn.auth_retry_exhausted",
                                Some(self.session_info.id.0.as_ref()),
                                Some(serde_json::json!({
                                    "loop_index": loop_index,
                                    "decision": match decision {
                                        AuthRetryDecision::RunawayGuard { .. } => "runaway_guard",
                                        _ => "exhausted",
                                    },
                                    "rejections": rejections,
                                    "authenticated": authenticated,
                                    "uncharged": uncharged,
                                    "wall_secs": wall.as_secs(),
                                    "awake_secs": awake.as_secs(),
                                    "suspended_secs": suspended.as_secs(),
                                })),
                            );
                            return Err(self.fail_turn_auth_budget_exhausted(msg).await);
                        }
                    }
                }
            };
            auth_retry_schedule.reset_on_success();
            transient_retry_attempts = 0;
            self.transient_episode_start.set(None);
            let model_elapsed_ms = model_timer.elapsed().as_millis() as u64;
            let usage = response.usage.as_ref();
            let prompt_tokens = usage.map(|u| u.prompt_tokens);
            let cached_prompt_tokens = usage.map(|u| u.cached_prompt_tokens);
            let completion_tokens = usage.map(|u| u.completion_tokens);
            let reasoning_tokens = usage.map(|u| u.reasoning_tokens);
            let ttft_ms = latency.time_to_first_token_ms;
            let tokens_per_sec = match completion_tokens {
                Some(ct) if ct > 0 => {
                    let decode_ms = match ttft_ms {
                        Some(ttft) if model_elapsed_ms > ttft => model_elapsed_ms - ttft,
                        _ => model_elapsed_ms,
                    };
                    (decode_ms > 0).then(|| {
                        let tps = f64::from(ct) * 1000.0 / decode_ms as f64;
                        (tps * 10.0).round() / 10.0
                    })
                }
                _ => None,
            };
            fuigo_telemetry::unified_log::info(
                "shell.turn.inference_done",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "loop_index": loop_index,
                    "model_elapsed_ms": model_elapsed_ms,
                    "elapsed_since_turn_start_ms": conv_turn_start.elapsed().as_millis() as u64,
                    "ttft_ms": ttft_ms,
                    "itl_p50_ms": latency.itl_p50_ms,
                    "attempts": latency.attempts,
                    "prompt_tokens": prompt_tokens,
                    "cached_prompt_tokens": cached_prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "reasoning_tokens": reasoning_tokens,
                    "tokens_per_sec": tokens_per_sec,
                })),
            );
            turn_span_totals.record(&tracing::Span::current(), &response);
            let _ = self.compaction.auto_compact_suppressed.compare_exchange(
                crate::session::compaction_config::SUPPRESS_UNTIL_SUCCESS,
                crate::session::compaction_config::SUPPRESS_NONE,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            );
            self.clear_auth_compact_suppression();
            let model_duration_ms = model_timer.elapsed().as_millis() as u64;
            {
                let model_id = self.current_model_id().await;
                fuigo_telemetry::session_ctx::log_event(
                    fuigo_telemetry::events::ModelResponseReceived {
                        model_id,
                        duration_ms: model_duration_ms,
                        stop_reason: response
                            .stop_reason
                            .as_ref()
                            .map(|r| format!("{r:?}").to_ascii_lowercase()),
                        prompt_tokens: response.usage.as_ref().map(|u| u.prompt_tokens),
                        completion_tokens: response.usage.as_ref().map(|u| u.completion_tokens),
                        reasoning_tokens: response.usage.as_ref().map(|u| u.reasoning_tokens),
                        cached_prompt_tokens: response
                            .usage
                            .as_ref()
                            .map(|u| u.cached_prompt_tokens),
                        cache_creation_tokens: response
                            .usage
                            .as_ref()
                            .map(|u| u.cache_creation_prompt_tokens),
                        cost_usd_ticks: response.cost_usd_ticks,
                    },
                );
            }
            self.record_response_token_usage(
                &response,
                Some(model_duration_ms),
                latency.last_attempt_total_tokens,
            );
            self.chat_state_handle
                .record_last_attempt_usage(latency.last_attempt_usage.clone());
            let usage_reported = latency.last_attempt_total_tokens.is_some();
            if usage_reported {
                self.send_available_commands_update().await;
            }
            // A resend may have lost its images or gained a nudge, so the estimate is not of what was counted
            if let (Some(model), Some(usage), 1) =
                (sent_model, &latency.last_attempt_usage, latency.attempts)
            {
                let counted = u64::from(usage.prompt_tokens.min(usage.total_tokens));
                let density = &self.compaction.density;
                density.replace(Some((model, sent_estimate, counted)));
            }
            let response_completed = self.response_completed_update(
                &response,
                sampling_cfg.as_ref().map(|cfg| &cfg.api_backend),
            );
            if let Some(mut pt) = prompt_timing.take() {
                pt.record_stream_latency(
                    latency.time_to_first_token_ms,
                    latency.time_to_last_byte_ms,
                );
                pt.record_model_result(
                    latency.attempts,
                    response.usage.as_ref().map(|u| u.completion_tokens),
                );
                let mcp_count = self.mcp_state.lock().await.configs.len() as u32;
                let mcp_tools = self
                    .tool_bridge_handle()
                    .tool_definitions()
                    .await
                    .iter()
                    .filter(|t| t.function.name.contains("__"))
                    .count() as u32;
                let turn_index = self
                    .chat_state_handle
                    .get_prompt_index()
                    .await
                    .saturating_sub(1) as u32;
                if turn_index == 0
                    && let Some(repo_status_wait_ms) = self.repo_status_prefetch.take_wait_ms()
                {
                    pt.record_repo_status_wait(repo_status_wait_ms);
                }
                pt.emit(
                    model_duration_ms,
                    turn_index,
                    mcp_count,
                    mcp_tools,
                    self.mcp_strategy.get(),
                    self.current_model_id().await,
                );
            }
            let mut tool_calls = response.tool_calls().to_vec();
            if !deferred_native.is_empty()
                && tool_calls
                    .iter()
                    .any(|call| deferred_native.contains_key(&call.name))
            {
                let current = self.present_tool_specs(
                    self.prepare_tool_definitions()
                        .await
                        .into_iter()
                        .map(ToolSpec::from)
                        .collect(),
                );
                for call in &tool_calls {
                    if let Some(expected) = deferred_native.get(&call.name) {
                        if !advertised_native.contains(&call.name) {
                            return Err(crate::acp_error::internal_error(
                                "Native tool was not advertised in this request; discover its schema with search_tool scope=native before calling it",
                            ));
                        }
                        if !current.iter().any(|tool| {
                            tool.name == call.name
                                && crate::session::tool_presentation::fingerprint(tool) == *expected
                        }) {
                            return Err(crate::acp_error::internal_error(
                                "Native tool schema changed during inference; refresh discovery before execution",
                            ));
                        }
                    }
                }
            }
            // An unadvertised action must never execute during the final-answer slot.
            if finalize_response
                && tool_calls
                    .iter()
                    .any(|call| !structured_output_tool || call.name != STRUCTURED_OUTPUT_TOOL)
            {
                // P144: the slot is the final answer's because a budget left nothing else. A model that
                // acts there anyway was refused by that budget, so the run ends as its typed denial
                // (`fuigo -p` exits 3, B4), not as an internal error (exit 1). A recall finalization
                // and a crash-recovery one have no budget behind them and keep the old error.
                if finalize_execution
                    && let Some(execution) = &execution
                    && let Ok(state) = execution.snapshot().await
                    && let Some(denial) =
                        crate::session::execution_state::budget_finalization_denial(&state)
                {
                    return Err(denial.to_acp_error());
                }
                return Err(crate::acp_error::internal_error(
                    "Tool call rejected during finalization",
                ));
            }
            let over_cap = self.media_gen_over_cap(&tool_calls);
            if step.can_recover()
                && response.stop_reason != Some(fuigo_sampling_types::StopReason::ContentFilter)
                && fuigo_tools::media_gen_limits::should_resample_egregious(
                    &over_cap,
                    media_gen_resamples,
                    MAX_MEDIA_GEN_OVER_CAP_RESAMPLES,
                )
            {
                media_gen_resamples += 1;
                let egregious: Vec<_> = over_cap.into_iter().filter(|o| o.is_egregious()).collect();
                let reminder = fuigo_tools::media_gen_limits::resample_reminder(&egregious);
                tracing::warn!(
                    session_id = %self.session_info.id,
                    resample = media_gen_resamples,
                    "media_gen 2x over-cap — discarding generation and resampling"
                );
                fuigo_telemetry::unified_log::info(
                    "shell.media_gen.batch_resampled",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "over": egregious.iter().map(|o| serde_json::json!({
                            "tool_name": o.name,
                            "total": o.total,
                            "max": o.max,
                        })).collect::<Vec<_>>(),
                        "attempt": media_gen_resamples,
                        "max_retries": MAX_MEDIA_GEN_OVER_CAP_RESAMPLES,
                    })),
                );
                self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
                    crate::extensions::notification::RetryState::Retrying {
                        attempt: media_gen_resamples,
                        max_retries: MAX_MEDIA_GEN_OVER_CAP_RESAMPLES,
                        reason: "Too many parallel media-gen calls; retrying".to_string(),
                        error_type: None,
                        upstream: Default::default(),
                        verdicts: None,
                        discard_emitted: false,
                        message_id: None,
                        stream_start_ms: None,
                    },
                ))
                .await;
                self.push_system_reminder(&reminder);
                continue;
            }
            metrics_drop_guard.record_model_response(tool_calls.len());
            if let Some(fp) = response
                .assistant()
                .and_then(|a| a.model_fingerprint.clone())
            {
                model_fingerprint = Some(fp);
            }
            let fallback_text = response.fallback_text();
            let stop_reason = response.stop_reason;
            let response_is_empty = response.is_empty();
            let turn_refused = stop_reason == Some(fuigo_sampling_types::StopReason::ContentFilter);
            // 26-4/26-5: what this reply did, for the end-of-turn rules of a turn started by a peer message.
            if peer_turn_bookkeeping {
                self.peer_admission.note_model_response(
                    tool_calls.len() + response.backend_tool_items().count(),
                    !response.assistant_text().trim().is_empty(),
                    turn_refused,
                );
            }
            let refusal_explanation = response.stop_message.clone();
            let final_answer_text = json_schema.is_some().then(|| response.assistant_text());
            let cut_call =
                if turn_refused || stop_reason == Some(fuigo_sampling_types::StopReason::Length) {
                    tool_calls.pop()
                } else {
                    None
                };
            match length_salvage_streak.on_sample(cut_call.is_some()) {
                LengthSalvageAction::Exhausted => {
                    tracing::error!(
                        session_id = %self.session_info.id,
                        max = MAX_OUTPUT_TOKEN_LIMIT_RETRIES,
                        "consecutive Length-salvaged tool-call samples hit the cap — failing the turn"
                    );
                    self.tool_context.fail_task_output_usage_closed();
                    return Err(self.fail_turn_length_salvage_exhausted().await);
                }
                LengthSalvageAction::Proceed { inject_reminder } => {
                    if inject_reminder && !turn_refused {
                        self.push_system_reminder(OUTPUT_TOKEN_LIMIT_REMINDER);
                    }
                }
                LengthSalvageAction::NotSalvage => {}
            }
            self.record_response_items(response.items, usage_reported)
                .await;
            self.unaccepted_output.accept();
            if let Some(text) = fallback_text {
                tracing::warn!(
                    text_len = text.len(),
                    "emitting fallback AgentMessageChunk — no text chunks were streamed"
                );
                self.send_update(
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(text)),
                    )),
                    None,
                )
                .await;
            }
            if turn_refused && response_is_empty {
                let mut notice = "The model provider refused to generate a response \
                     for this turn (content filter)."
                    .to_string();
                if let Some(explanation) = refusal_explanation.as_deref() {
                    notice.push_str("\n\nProvider explanation: ");
                    notice.push_str(explanation);
                }
                tracing::warn!(
                    has_explanation = refusal_explanation.is_some(),
                    "model response was a provider refusal — emitting notice chunk"
                );
                self.send_update(
                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                        acp::ContentBlock::Text(acp::TextContent::new(notice)),
                    )),
                    None,
                )
                .await;
            }
            self.send_buffered_fuigo_update(response_completed).await;
            let schema_complete_at_cap = if stop_reason
                == Some(fuigo_sampling_types::StopReason::Length)
                && tool_calls.is_empty()
                && cut_call.is_none()
                && salvage.enabled()
                && let Some(validator) = structured_output_validator.as_ref()
            {
                let report = self.chat_state_handle.get_trailing_assistant_report().await;
                report.and_then(|text| validate_structured_output(validator, &text).ok())
            } else {
                None
            };
            if let Some(value) = &schema_complete_at_cap {
                fuigo_telemetry::unified_log::info(
                    "shell.turn.length_schema_complete_at_cap",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "continue_attempts": salvage.continues(),
                        "continue_budget": salvage.budget(),
                        "document_len": value.to_string().len(),
                    })),
                );
            }
            if stop_reason == Some(fuigo_sampling_types::StopReason::Length)
                && tool_calls.is_empty()
                && cut_call.is_none()
                && schema_complete_at_cap.is_none()
            {
                match salvage.on_length_stop(step.can_recover()) {
                    super::length_salvage::SalvageStep::Continue { inject_reminder } => {
                        if inject_reminder {
                            let tag = self.reminder_wrapper_tag();
                            self.chat_state_handle.push_user_message(
                                ConversationItem::length_continue_reminder(format!(
                                    "<{tag}>{}</{tag}>",
                                    super::length_salvage::LENGTH_CONTINUE_REMINDER_BODY
                                )),
                            );
                        }
                        tracing::warn!(
                            session_id = %self.session_info.id,
                            retry = salvage.continues(),
                            max = salvage.budget(),
                            "Output token limit exceeded — injecting reminder and retrying"
                        );
                        fuigo_telemetry::unified_log::warn(
                            "shell.turn.length_truncation_continue",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "continue_attempts": salvage.continues(),
                                "continue_budget": salvage.budget(),
                            })),
                        );
                        continue;
                    }
                    super::length_salvage::SalvageStep::Exhaust => {
                        tracing::error!(
                            session_id = %self.session_info.id,
                            retries = salvage.continues(),
                            "Output token limit retries exhausted, completing the turn truncated"
                        );
                        fuigo_telemetry::unified_log::warn(
                            "shell.turn.length_truncation_exhausted",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "continue_attempts": salvage.continues(),
                                "continue_budget": salvage.budget(),
                            })),
                        );
                    }
                    super::length_salvage::SalvageStep::None => {}
                }
            }
            if let Some(call) = &cut_call {
                self.answer_without_running(
                    &call.id,
                    &call.name,
                    &call.arguments,
                    if turn_refused {
                        CUT_BY_FILTER_CALL_RESULT
                    } else {
                        CUT_CALL_RESULT
                    }
                    .to_string(),
                    true,
                )
                .await?;
                if tool_calls.is_empty() && !turn_refused && !step.can_recover() {
                    self.tool_context.fail_task_output_usage_closed();
                    return Err(self.fail_turn_length_salvage_exhausted().await);
                }
            }
            if tool_calls.is_empty() && (cut_call.is_none() || !step.can_recover()) {
                if !finalize_response
                    && !schema_ok
                    && !turn_refused
                    && !salvage.is_truncated()
                    && step.can_recover()
                    && let Some(gate_cfg) = self.todo_gate_policy()
                {
                    let collected = self.collect_todo_gate_input(req_id).await;
                    let input = collected.as_input();
                    if let TodoGateDecision::Nudge { reminder, reason } = evaluate_todo_gate(&input)
                    {
                        if todo_gate_fires < gate_cfg.max_fires_per_prompt {
                            todo_gate_fires += 1;
                            tracing::info!(
                                prompt_id = %req_id,
                                pending = ?input.pending,
                                unbacked_in_progress = ?input.in_progress_unbacked,
                                backed_in_progress = ?input.in_progress_backed,
                                backing_task_count = input.backing_task_count,
                                todo_gate_fires,
                                reason = reason.as_str(),
                                "turn-end TodoGate: nudging model to advance remaining todos"
                            );
                            self.events
                                .emit(crate::session::events::Event::TodoGateFired {
                                    fires: todo_gate_fires,
                                    pending: input.pending.len(),
                                    in_progress: input.in_progress_unbacked.len()
                                        + input.in_progress_backed.len(),
                                    reason: reason.as_str(),
                                });
                            let rendered = self
                                .tool_bridge_handle()
                                .render_prompt(&reminder, &serde_json::json!({}))
                                .await
                                .unwrap_or(reminder);
                            self.push_system_reminder(&rendered);
                            salvage.step_boundary();
                            continue;
                        }
                        let cap = gate_cfg.max_fires_per_prompt;
                        tracing::warn!(
                            prompt_id = %req_id,
                            todo_gate_cap = cap,
                            "turn-end TodoGate: exhausted retries, falling through"
                        );
                        self.events
                            .emit(crate::session::events::Event::TodoGateExhausted {
                                pending: input.pending.len(),
                            });
                        self.push_system_reminder(&format!(
                            "The agent attempted to end this turn {cap} times \
                             with todos still pending or in_progress. Falling through \
                             to user. If you want autonomous progress, prompt the agent \
                             to continue explicitly, or clean up the todo list."
                        ));
                    }
                }
                match self.drain_turn_interjections(true).await {
                    Err(stop) => return Ok(stop),
                    Ok(false) => {}
                    Ok(true) => {
                        step.next();
                        salvage.round_boundary();
                        tracing::info!(
                            "Drained interjection(s) before turn completion; continuing"
                        );
                        continue;
                    }
                }
                let snapshot = self
                    .finalize_turn_bookkeeping(
                        req_id,
                        conv_turn_start,
                        &turn_span_totals,
                        model_fingerprint.clone(),
                    )
                    .await;
                match self.drain_turn_interjections(false).await {
                    Err(stop) => return Ok(stop),
                    Ok(false) => {}
                    Ok(true) => {
                        step.next();
                        salvage.round_boundary();
                        tracing::info!(
                            "Drained late interjection(s) during turn-end bookkeeping; continuing"
                        );
                        continue;
                    }
                }
                let structured_output = match (
                    structured_output_validator.as_ref(),
                    final_answer_text.as_ref(),
                ) {
                    _ if schema_complete_at_cap.is_some() => schema_complete_at_cap.map(Ok),
                    (Some(validator), Some(text)) => {
                        let joined = if salvage.any_continues() {
                            self.chat_state_handle.get_trailing_assistant_report().await
                        } else {
                            None
                        };
                        Some(validate_structured_output(
                            validator,
                            joined.as_deref().unwrap_or(text),
                        ))
                    }
                    _ => None,
                };
                return Ok(TurnOutcome::Completed {
                    snapshot: Box::new(snapshot),
                    tools_called: turn_tools_called,
                    structured_output,
                    stop: if turn_refused {
                        CompletedStop::Refusal(refusal_explanation.clone().unwrap_or_default())
                    } else if salvage.is_truncated() {
                        CompletedStop::MaxTokens
                    } else {
                        CompletedStop::EndTurn
                    },
                });
            }
            if !tool_calls.is_empty() {
                step.next();
            }
            salvage.step_boundary();
            if finalize_response && tool_calls.is_empty() {
                continue;
            }
            if structured_output_tool && let Some(validator) = structured_output_validator.as_ref()
            {
                match self
                    .handle_structured_output_tool_call(
                        &mut tool_calls,
                        validator,
                        &mut structured_output_retries,
                    )
                    .await
                {
                    StructuredOutputStep::Complete(validated) => {
                        turn_tools_called.push(STRUCTURED_OUTPUT_TOOL.to_string());
                        let snapshot = self
                            .finalize_turn_bookkeeping(
                                req_id,
                                conv_turn_start,
                                &turn_span_totals,
                                model_fingerprint.clone(),
                            )
                            .await;
                        return Ok(TurnOutcome::Completed {
                            snapshot: Box::new(snapshot),
                            tools_called: turn_tools_called,
                            structured_output: Some(validated),
                            stop: if salvage.is_truncated() {
                                CompletedStop::MaxTokens
                            } else {
                                CompletedStop::EndTurn
                            },
                        });
                    }
                    StructuredOutputStep::Retry => continue,
                    StructuredOutputStep::Proceed => {}
                }
            }
            for tc in &tool_calls {
                if let Some((server, tool)) =
                    crate::session::mcp_servers::parse_mcp_tool_name(&tc.name)
                {
                    let span = tracing::Span::current();
                    span.record("mcp_server.name", server.as_str());
                    span.record("mcp_tool.name", tool.as_str());
                }
                turn_tools_called.push(tc.name.clone());
            }
            let step_signature = step_signature(&tool_calls);
            let step_tool_name = tool_calls
                .iter()
                .map(|tc| tc.name.clone())
                .min()
                .unwrap_or_default();
            let tool_bridge = self.tool_bridge_handle();
            let step_tool_kinds = tool_calls
                .iter()
                .map(|tc| tool_bridge.tool_kind(&tc.name))
                .collect::<Vec<_>>();
            let memory_only_batch = !step_tool_kinds.is_empty()
                && step_tool_kinds
                    .iter()
                    .all(|kind| matches!(kind, Some(ToolKind::MemorySearch | ToolKind::MemoryGet)));
            let step_problematic = step_is_problematically_repeating(&step_tool_kinds);
            let is_true_noop = self.is_run_true_step(&tool_calls).await;
            identical_tool_calls.observe(
                &step_signature,
                &step_tool_name,
                step_problematic,
                is_true_noop,
            );
            if is_true_noop {
                fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::ShellTrueNoop {
                    tool_name: step_tool_name.clone(),
                });
            }
            let tool_call_responses: Vec<ToolCallResponse> = tool_calls
                .into_iter()
                .map(|tc| ToolCallResponse {
                    id: tc.id.as_ref().to_owned(),
                    kind: "function".to_string(),
                    function: crate::sampling::types::ToolCallFunction {
                        name: tc.name,
                        arguments: tc.arguments.as_ref().to_owned(),
                    },
                })
                .collect();
            self.emit_event(crate::session::events::Event::PhaseChanged {
                phase: crate::session::events::Phase::ToolExecution,
            });
            self.observability_bridge
                .emit(
                    fuigo_tool_protocol::session_event::SessionEvent::PhaseChanged {
                        phase: fuigo_tool_protocol::session_event::SessionPhase::ToolExecution,
                    },
                )
                .await;
            // Memory tools stay advertised after the recall limit (a constant tool list); a call past the limit is
            // answered with an error result instead of running, so the model sees the limit without a failed turn.
            let tool_call_responses = if recall_exhausted && !finalize_response {
                self.reject_memory_calls_after_limit(tool_call_responses)
                    .await?
            } else {
                tool_call_responses
            };
            let execution_tool_ids = tool_call_responses
                .iter()
                .map(|call| call.id.clone())
                .collect::<Vec<_>>();
            if let Some(execution) = &execution {
                execution
                    .tools(execution_tool_ids.clone())
                    .await
                    .map_err(|_| {
                        crate::acp_error::session_storage(
                            "Tool execution admission not durable or finalizing",
                        )
                    })?;
            }
            let execute_tool_calls_result = self.execute_tool_calls(tool_call_responses).await;
            if execute_tool_calls_result.is_ok()
                && !matches!(&execute_tool_calls_result, Ok(ToolLoop::Cancelled))
                && let Some(execution) = &execution
            {
                execution
                    .tools_settled(execution_tool_ids)
                    .await
                    .map_err(|_| {
                        crate::acp_error::session_storage("Tool execution settlement not durable")
                    })?;
            }
            if let Ok(outcome) = execute_tool_calls_result {
                let followup = matches!(outcome, ToolLoop::FollowupMessage(_));
                if let Some(stop) = self.tool_turn_outcome(outcome).await {
                    return Ok(stop);
                }
                if followup {
                    continue;
                }
            }
            if let Some(stop) =
                broken_tool_calls_stop(self.doom_loop_turn_tally.lock().broken_tool_calls)
            {
                tracing::warn!(
                    session_id = %self.session_info.id,
                    "ending turn after consecutive broken tool calls"
                );
                return Err(stop);
            }
            memory_recall_rounds = if memory_only_batch {
                memory_recall_rounds + 1
            } else {
                0
            };
            let next_turn = tool_turn_count + 1;
            if let Some(limit) = self.max_turns
                && next_turn > limit
            {
                tracing::info!(
                    session_id = %self.session_info.id,
                    tool_turn_count,
                    limit,
                    "max-turns limit reached, stopping"
                );
                return Ok(TurnOutcome::MaxTurnsReached { limit });
            }
            tool_turn_count = next_turn;
            if self.tool_context.task_output_token_budget.is_none()
                && let Some(trigger_info) = self.check_preflight_overflow().await
            {
                if let Err(e) = self.run_auto_compaction(trigger_info, false).await {
                    tracing::error!(error = %crate::sampling::error::acp_error_text(&e), "Preflight overflow compaction failed");
                    if self.is_terminal_prompt_refusal(&e) {
                        return Err(e);
                    }
                    if Self::is_auth_compact_error(&e) {
                        return Err(self.surface_compact_auth_failure(e).await);
                    }
                }
                continue;
            }
        }
    }
}
/// Discard an egregious (2x cap) media-gen generation and re-sample this many times; later over-caps in the same turn use first-K.
const MAX_MEDIA_GEN_OVER_CAP_RESAMPLES: u32 = 1;
/// Tool kinds whose identical repeats are almost never productive, so they get tighter thresholds than everything else.
/// A production turn repeated one `ToolKind::Plan` call (`todo_write`) with byte-identical arguments 12 times (224 in the turn).
/// Replaying it showed the model answers the user as soon as it is interrupted.
/// `ToolKind::Read` behaves the same way: re-reading the same path with the same range returns the same bytes.
///
/// Matched by kind, not by wire name.
/// Names are client-renameable and vary by toolset (`read_file`, `hashline_read`, `Read`; `todo_write`, `todowrite`); the registered kind does not.
/// Unregistered names (MCP tools) resolve to `None` and fall through to the looser tier, as does any kind added later.
/// An identical repeat there can be legitimate, such as polling a job or re-running a command after an external change.
fn is_problematically_repeating_kind(kind: Option<ToolKind>) -> bool {
    matches!(kind, Some(ToolKind::Read | ToolKind::Plan))
}
/// Whether a whole sampling step belongs in the tight tier: every call in it must be a problematically repeating kind.
///
/// Order-insensitive, like [`step_signature`]: a reordered step is the same step, so it must not flip tiers.
/// Requiring *every* call, rather than any, keeps a mixed step in the looser tier.
/// One call that can legitimately repeat (polling a job) makes repeating the whole step legitimate.
fn step_is_problematically_repeating(kinds: &[Option<ToolKind>]) -> bool {
    !kinds.is_empty()
        && kinds
            .iter()
            .all(|kind| is_problematically_repeating_kind(*kind))
}
/// Model replies in a row whose tool calls could not run (unreadable arguments or an unknown tool) after which the turn ends.
/// The tight identical-call limit: below the 12 that end a run of identical loose calls, so this message comes first.
pub(super) const MAX_CONSECUTIVE_BROKEN_TOOL_CALLS: u32 = 8;
/// The error that ends a turn after [`MAX_CONSECUTIVE_BROKEN_TOOL_CALLS`] broken replies in a row.
pub(super) fn broken_tool_calls_stop(broken: u32) -> Option<acp::Error> {
    (broken >= MAX_CONSECUTIVE_BROKEN_TOOL_CALLS).then(|| {
        crate::acp_error::internal_error(format!(
            "Stopped after {broken} replies in a row with tool calls that could not run (unreadable arguments or an unknown tool). \
             The model keeps sending malformed calls; send your request again, or switch to another model."
        ))
    })
}
pub(super) const NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS: u32 = 4;
pub(super) const NUDGE_AFTER_IDENTICAL_TOOL_CALLS: u32 = 8;
pub(super) const MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS: u32 = 8;
pub(super) const MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS: u32 = 12;
const MAX_CONSECUTIVE_TRUE_NOOPS: u32 = 4;
const _: () = assert!(
    NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS < MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS
);
const _: () = assert!(NUDGE_AFTER_IDENTICAL_TOOL_CALLS < MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS);
const ACTION_STATIONARITY_NUDGE_TEMPLATE: &str = "You have called the same tool \
     (`${{ tool_name }}`) with the exact same arguments ${{ run_len }} times in a row — \
     you appear to be stuck in a polling loop. Stop repeating this call. If you are \
     waiting on a long-running job or command, use a background task${%- if tools.by_kind.monitor %} \
     or the `${{ tools.by_kind.monitor }}` tool${%- endif %}, or run a single `sleep` and \
     then check once — do not poll in a tight loop. If you cannot make progress, stop and \
     tell the user what you are waiting for. This turn will be halted automatically if the \
     identical call keeps repeating.";
fn hash_step_signature(signature: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    signature.hash(&mut hasher);
    hasher.finish()
}
fn command_is_true(cmd: &str) -> bool {
    cmd.trim().eq_ignore_ascii_case("true")
}
/// Recursively sort object keys so the same arguments compare equal however the model happened to serialize them.
/// `{"path":"x","limit":10}` and `{"limit":10,"path":"x"}` are the same call.
/// Array order is left alone: it is semantic (a todo list, a batch of edits), so reordering one is a real change.
///
/// `serde_json` is built with `preserve_order` here, so a `Map` keeps insertion order and re-inserting in sorted order is what makes this canonical.
fn canonicalize_json(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut entries: Vec<_> = map.into_iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.cmp(b));
            serde_json::Value::Object(
                entries
                    .into_iter()
                    .map(|(k, v)| (k, canonicalize_json(v)))
                    .collect(),
            )
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.into_iter().map(canonicalize_json).collect())
        }
        other => other,
    }
}
/// Signature of one sampling step: every tool call it emitted, each canonicalized, then sorted.
/// Re-emitting the same set of parallel calls in a different order thus does not read as progress.
///
/// Arguments that do not parse as JSON fall back to their trimmed raw text, which is the pre-canonicalization behaviour.
fn step_signature(tool_calls: &[fuigo_sampling_types::conversation::ToolCall]) -> String {
    let mut parts: Vec<String> = tool_calls
        .iter()
        .map(|tc| {
            let args = serde_json::from_str::<serde_json::Value>(tc.arguments.as_ref())
                .map(|v| canonicalize_json(v).to_string())
                .unwrap_or_else(|_| tc.arguments.trim().to_string());
            format!("{}\u{1f}{}", tc.name, args)
        })
        .collect();
    parts.sort();
    parts.join("\u{1e}")
}
#[derive(Default)]
struct IdenticalToolCallRun {
    last_signature_hash: Option<u64>,
    tool_name: String,
    /// Whether the repeated step is in the tight threshold tier.
    /// Decided by the registered kinds of every call in it (see [`step_is_problematically_repeating`]).
    problematically_repeating_step: bool,
    run_len: u32,
    is_true_noop_run: bool,
    nudged: bool,
}
impl IdenticalToolCallRun {
    fn observe(
        &mut self,
        signature: &str,
        tool_name: &str,
        problematically_repeating_step: bool,
        is_true_noop: bool,
    ) -> u32 {
        let hash = hash_step_signature(if is_true_noop {
            "\0true_noop"
        } else {
            signature
        });
        if self.last_signature_hash == Some(hash) {
            self.run_len += 1;
        } else {
            self.run_len = 1;
            self.last_signature_hash = Some(hash);
            self.is_true_noop_run = is_true_noop;
            self.nudged = false;
        }
        self.tool_name = tool_name.to_string();
        self.problematically_repeating_step = problematically_repeating_step;
        self.run_len
    }
    /// Whether this run gets the tighter nudge and hard-stop thresholds (see [`step_is_problematically_repeating`]).
    fn is_problematically_repeating(&self) -> bool {
        !self.is_true_noop_run && self.problematically_repeating_step
    }
    fn nudge_threshold(&self) -> u32 {
        if self.is_problematically_repeating() {
            NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS
        } else {
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS
        }
    }
    /// Once per identical run at/after the nudge threshold. Call only after results are committed.
    ///
    /// `true` keepalive runs are exempt: they end the turn silently at [`MAX_CONSECUTIVE_TRUE_NOOPS`] rather than being told to stop polling.
    fn take_nudge(&mut self) -> bool {
        let fire = !self.is_true_noop_run && self.run_len >= self.nudge_threshold() && !self.nudged;
        self.nudged |= fire;
        fire
    }
    fn hard_stop_threshold(&self) -> u32 {
        if self.is_true_noop_run {
            MAX_CONSECUTIVE_TRUE_NOOPS
        } else if self.is_problematically_repeating() {
            MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS
        } else {
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        }
    }
}
#[cfg(test)]
mod identical_tool_call_run_tests {
    use super::{
        IdenticalToolCallRun, MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS,
        MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS, MAX_CONSECUTIVE_TRUE_NOOPS,
        NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS, NUDGE_AFTER_IDENTICAL_TOOL_CALLS, ToolKind,
        command_is_true, step_is_problematically_repeating, step_signature,
    };
    #[test]
    fn identical_non_true_resets_and_caps_at_the_hard_limit() {
        let mut run = IdenticalToolCallRun::default();
        assert_eq!(run.observe("a", "a", false, false), 1);
        assert_eq!(run.observe("a", "a", false, false), 2);
        assert_eq!(run.observe("b", "b", false, false), 1);
        let mut last = 0;
        for _ in 0..MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS {
            last = run.observe("same", "same", false, false);
        }
        assert_eq!(last, MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS);
        assert_eq!(
            run.hard_stop_threshold(),
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        );
    }
    #[test]
    fn true_noops_chain_across_args_and_stop_at_4() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..=4 {
            assert_eq!(run.observe(&format!("sig{i}"), "bash", false, true), i);
        }
        assert!(run.is_true_noop_run);
        assert_eq!(run.hard_stop_threshold(), MAX_CONSECUTIVE_TRUE_NOOPS);
        assert_eq!(run.observe("squeue", "bash", false, false), 1);
        assert!(!run.is_true_noop_run);
    }
    /// Reordering argument keys, or reordering the calls within one step, is the same step.
    /// Otherwise a loop could evade the counter by shuffling either one.
    #[test]
    fn step_signature_ignores_key_order_and_call_order() {
        let call = |name: &str, args: &str| fuigo_sampling_types::conversation::ToolCall {
            id: "id".into(),
            name: name.to_string(),
            arguments: args.into(),
        };
        assert_eq!(
            step_signature(&[call("read_file", r#"{"path":"a","limit":10}"#)]),
            step_signature(&[call("read_file", r#"{"limit":10,"path":"a"}"#)]),
            "key order must not matter"
        );
        assert_eq!(
            step_signature(&[call("read_file", r#"{"a":{"x":1,"y":2}}"#)]),
            step_signature(&[call("read_file", r#"{"a":{"y":2,"x":1}}"#)]),
            "nested key order must not matter"
        );
        let a = call("read_file", r#"{"path":"a"}"#);
        let b = call("read_file", r#"{"path":"b"}"#);
        assert_eq!(
            step_signature(&[a.clone(), b.clone()]),
            step_signature(&[b, a]),
            "order of parallel calls must not matter"
        );
        assert_ne!(
            step_signature(&[call("read_file", r#"{"path":"a"}"#)]),
            step_signature(&[call("read_file", r#"{"path":"b"}"#)])
        );
        assert_ne!(
            step_signature(&[call("todo_write", r#"{"todos":[1,2]}"#)]),
            step_signature(&[call("todo_write", r#"{"todos":[2,1]}"#)])
        );
        assert_ne!(
            step_signature(&[call("x", "not json a")]),
            step_signature(&[call("x", "not json b")])
        );
    }
    #[test]
    fn command_is_true_trim_and_case() {
        assert!(command_is_true("true"));
        assert!(command_is_true(" TRUE "));
        assert!(!command_is_true("true && echo hi"));
        assert!(!command_is_true("lisa status"));
    }
    #[test]
    fn nudge_latch_fires_once_per_run_after_threshold() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..NUDGE_AFTER_IDENTICAL_TOOL_CALLS {
            assert_eq!(run.observe("poll", "get_task_output", false, false), i);
            assert!(
                !run.take_nudge(),
                "must not nudge before threshold; run_len={i}"
            );
        }
        assert_eq!(
            run.observe("poll", "get_task_output", false, false),
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS
        );
        assert!(run.take_nudge());
        assert!(!run.take_nudge());
        assert_eq!(
            run.observe("poll", "get_task_output", false, false),
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS + 1
        );
        assert!(!run.take_nudge());
        assert_eq!(run.observe("other", "bash", false, false), 1);
        assert!(!run.nudged);
        assert!(!run.take_nudge());
    }
    /// `ToolKind::Read` / `ToolKind::Plan` (`read_file` / `todo_write`) nudge and stop earlier than everything else.
    /// Everything else includes tools with no registered kind.
    #[test]
    fn problematically_repeating_tools_use_the_tighter_thresholds() {
        for tool in ["read_file", "todo_write"] {
            let mut run = IdenticalToolCallRun::default();
            for i in 1..NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS {
                assert_eq!(run.observe("same", tool, true, false), i);
                assert!(!run.take_nudge(), "{tool} must not nudge at run_len={i}");
            }
            assert_eq!(
                run.observe("same", tool, true, false),
                NUDGE_AFTER_IDENTICAL_PROBLEMATIC_TOOL_CALLS
            );
            assert!(run.take_nudge(), "{tool} must nudge at its own threshold");
            assert!(run.is_problematically_repeating());
            assert_eq!(
                run.hard_stop_threshold(),
                MAX_CONSECUTIVE_IDENTICAL_PROBLEMATIC_TOOL_CALLS
            );
        }
        let mut run = IdenticalToolCallRun::default();
        for i in 1..NUDGE_AFTER_IDENTICAL_TOOL_CALLS {
            assert_eq!(run.observe("same", "run_terminal_command", false, false), i);
            assert!(
                !run.take_nudge(),
                "loose tier must not nudge at run_len={i}"
            );
        }
        assert_eq!(
            run.observe("same", "run_terminal_command", false, false),
            NUDGE_AFTER_IDENTICAL_TOOL_CALLS
        );
        assert!(run.take_nudge());
        assert!(!run.is_problematically_repeating());
        assert_eq!(
            run.hard_stop_threshold(),
            MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS
        );
    }
    /// A step is in the tight tier only when every call in it is `Read`/`Plan`.
    /// The answer must not depend on the order the model emitted them in.
    #[test]
    fn step_tier_needs_every_call_and_ignores_order() {
        let read = Some(ToolKind::Read);
        let plan = Some(ToolKind::Plan);
        let exec = Some(ToolKind::Execute);
        assert!(step_is_problematically_repeating(&[read]));
        assert!(step_is_problematically_repeating(&[plan]));
        assert!(step_is_problematically_repeating(&[read, plan]));
        assert!(!step_is_problematically_repeating(&[exec]));
        assert!(!step_is_problematically_repeating(&[None]));
        assert!(!step_is_problematically_repeating(&[]));
        assert!(!step_is_problematically_repeating(&[read, exec]));
        assert!(!step_is_problematically_repeating(&[exec, read]));
    }
    /// A `true` keepalive run must end the turn silently at MAX_CONSECUTIVE_TRUE_NOOPS instead of being told to stop polling.
    /// This holds even though it passes the nudge threshold.
    #[test]
    fn true_noop_runs_are_never_nudged() {
        let mut run = IdenticalToolCallRun::default();
        for i in 1..=MAX_CONSECUTIVE_TRUE_NOOPS {
            assert_eq!(run.observe(&format!("sig{i}"), "bash", false, true), i);
            assert!(
                !run.take_nudge(),
                "keepalive run must not nudge; run_len={i}"
            );
        }
        assert_eq!(run.hard_stop_threshold(), MAX_CONSECUTIVE_TRUE_NOOPS);
        let mut last = 0;
        for _ in 0..NUDGE_AFTER_IDENTICAL_TOOL_CALLS {
            last = run.observe("poll", "get_task_output", false, false);
        }
        assert_eq!(last, NUDGE_AFTER_IDENTICAL_TOOL_CALLS);
        assert!(run.take_nudge());
    }
}
#[cfg(test)]
mod user_echo_broadcast_tests {
    use super::{InputOrigin, PromptOrigin, UserEchoMode, user_echo_mode};
    fn origin(prompt_id: &str) -> InputOrigin {
        InputOrigin::new(PromptOrigin::from_prompt_id(prompt_id))
    }
    /// Notification-drain: persisted (rewind/fork count user-chunk runs as turn boundaries) but never broadcast live.
    /// The pager hides it via the `hideFromScrollback` chunk meta.
    #[test]
    fn notification_drain_turn_is_persist_only() {
        assert_eq!(
            user_echo_mode(
                "notifications-019e0000-0000-7000-8000-0000000000aa",
                &origin("notifications-uuid"),
            ),
            UserEchoMode::PersistOnly
        );
    }
    /// Real user prompts, cron (`/loop`) fires, and other turns still broadcast live so multi-client / dashboard viewers stay in sync.
    #[test]
    fn user_and_cron_turns_broadcast_live() {
        assert_eq!(
            user_echo_mode("my-prompt", &origin("my-prompt")),
            UserEchoMode::Broadcast
        );
        assert_eq!(
            user_echo_mode("scheduler-fired-abc", &origin("scheduler-fired-abc")),
            UserEchoMode::Broadcast
        );
        assert_eq!(
            user_echo_mode("task-completed-bg-1", &origin("task-completed-bg-1")),
            UserEchoMode::Broadcast
        );
        assert_eq!(
            user_echo_mode("subagent-completed-xyz", &origin("subagent-completed-xyz")),
            UserEchoMode::Broadcast
        );
    }
    /// Interject-fallback turns are persist-only.
    /// Every pane already rendered the text from the `fuigo/session/interjection` broadcast, so a live echo would duplicate the block.
    #[test]
    fn interject_fallback_turn_is_persist_only() {
        assert_eq!(
            user_echo_mode(
                "interject-fallback-019e24b7",
                &origin("interject-fallback-019e24b7")
            ),
            UserEchoMode::PersistOnly
        );
    }
}
#[cfg(test)]
mod structured_output_validation_tests {
    use super::validate_structured_output;
    fn validator() -> Result<jsonschema::Validator, String> {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"name": {"type": "string"}, "age": {"type": "integer"}},
            "required": ["name", "age"],
            "additionalProperties": false,
        });
        jsonschema::validator_for(&schema).map_err(|e| e.to_string())
    }
    #[test]
    fn accepts_conforming_json() {
        let v = validate_structured_output(&validator(), r#"{"name":"alice","age":30}"#).unwrap();
        assert_eq!(v["name"], "alice");
    }
    #[test]
    fn rejects_non_json() {
        let err = validate_structured_output(&validator(), "not json").unwrap_err();
        assert!(err.starts_with("model output was not valid JSON: "));
    }
    #[test]
    fn rejects_schema_violation() {
        let err = validate_structured_output(&validator(), r#"{"name":"alice"}"#).unwrap_err();
        assert!(err.starts_with("output does not match the required schema: "));
    }
    #[test]
    fn surfaces_invalid_schema_error() {
        let bad: Result<jsonschema::Validator, String> = Err("invalid output schema: boom".into());
        let err = validate_structured_output(&bad, r#"{"name":"alice","age":1}"#).unwrap_err();
        assert_eq!(err, "invalid output schema: boom");
    }
}
#[cfg(test)]
mod last_sample_span_tests {
    use super::{TurnSpanTotals, record_failed_sample_on_turn_span};
    use fuigo_sampling_types::conversation::{
        ConversationItem, ConversationResponse, StopReason, TokenUsage, ToolCall,
    };
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
    use tracing_subscriber::registry::LookupSpan;
    use tracing_subscriber::util::SubscriberInitExt;
    /// Last-write value per field, the view the OTel bridge exports.
    #[derive(Default)]
    struct Fields {
        strs: BTreeMap<String, String>,
        i64s: BTreeMap<String, i64>,
        bools: BTreeMap<String, bool>,
    }
    struct FieldVisitor<'a>(&'a mut Fields);
    impl Visit for FieldVisitor<'_> {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0
                .strs
                .insert(field.name().to_string(), value.to_string());
        }
        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.i64s.insert(field.name().to_string(), value);
        }
        fn record_bool(&mut self, field: &Field, value: bool) {
            self.0.bools.insert(field.name().to_string(), value);
        }
        fn record_debug(&mut self, _field: &Field, _value: &dyn std::fmt::Debug) {}
    }
    struct RecordCapture {
        fields: Arc<Mutex<Fields>>,
    }
    impl<S: tracing::Subscriber + for<'a> LookupSpan<'a>> Layer<S> for RecordCapture {
        fn on_new_span(
            &self,
            attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::Id,
            _ctx: Context<'_, S>,
        ) {
            attrs.record(&mut FieldVisitor(&mut self.fields.lock().unwrap()));
        }
        fn on_record(
            &self,
            _id: &tracing::Id,
            values: &tracing::span::Record<'_>,
            _ctx: Context<'_, S>,
        ) {
            values.record(&mut FieldVisitor(&mut self.fields.lock().unwrap()));
        }
    }
    fn capture() -> (Arc<Mutex<Fields>>, tracing::subscriber::DefaultGuard) {
        let fields = Arc::new(Mutex::new(Fields::default()));
        let subscriber = tracing_subscriber::registry().with(RecordCapture {
            fields: fields.clone(),
        });
        (fields, subscriber.set_default())
    }
    /// Declares the same fields as the real turn span's `#[instrument]`.
    fn turn_span() -> tracing::Span {
        tracing::info_span!(
            "session.process_conversation_turn",
            input_tokens = tracing::field::Empty,
            output_tokens = tracing::field::Empty,
            cache_read_tokens = tracing::field::Empty,
            stop_reason = tracing::field::Empty,
            response.has_tool_call = tracing::field::Empty,
            last_sample.stop_reason = tracing::field::Empty,
            last_sample.has_tool_call = tracing::field::Empty,
            last_sample.output_tokens = tracing::field::Empty,
        )
    }
    fn sample(
        stop_reason: Option<StopReason>,
        with_tool_call: bool,
        completion_tokens: u32,
    ) -> ConversationResponse {
        let mut response = ConversationResponse {
            items: vec![ConversationItem::assistant("")],
            stop_reason,
            usage: Some(TokenUsage {
                prompt_tokens: 100,
                completion_tokens,
                total_tokens: 100 + completion_tokens,
                reasoning_tokens: 0,
                cached_prompt_tokens: 0,
                cache_creation_prompt_tokens: 0,
            }),
            cost_usd_ticks: None,
            message_chunks_emitted: 0,
            doom_loop_signals: Vec::new(),
            stop_message: None,
            message_id: None,
            raw_stop_reason: None,
            stop_sequence: None,
        };
        if with_tool_call && let Some(a) = response.assistant_mut() {
            a.tool_calls.push(ToolCall {
                id: "call-1".into(),
                name: "bash".to_string(),
                arguments: "{}".into(),
            });
        }
        response
    }
    /// Two delivered samples: legacy fields aggregate, `last_sample.*` tracks the final one.
    #[test]
    fn last_sample_fields_track_final_sample_while_legacy_fields_aggregate() {
        let (fields, _guard) = capture();
        let span = turn_span();
        let mut totals = TurnSpanTotals::default();
        totals.record(&span, &sample(Some(StopReason::ToolCalls), true, 40));
        totals.record(&span, &sample(Some(StopReason::Length), false, 7));
        let f = fields.lock().unwrap();
        assert_eq!(
            f.strs.get("stop_reason").map(String::as_str),
            Some(StopReason::Length.as_str())
        );
        assert_eq!(f.bools.get("response.has_tool_call"), Some(&true));
        assert_eq!(f.i64s.get("output_tokens"), Some(&47));
        assert_eq!(
            f.strs.get("last_sample.stop_reason").map(String::as_str),
            Some(StopReason::Length.as_str())
        );
        assert_eq!(f.bools.get("last_sample.has_tool_call"), Some(&false));
        assert_eq!(f.i64s.get("last_sample.output_tokens"), Some(&7));
    }
    /// tool_calls success then MaxTokensTruncation failure: `last_sample.*` attributes the dying sample.
    #[test]
    fn failed_length_sample_is_attributed_while_legacy_stop_reason_keeps_last_write() {
        let (fields, _guard) = capture();
        let span = turn_span();
        let mut totals = TurnSpanTotals::default();
        totals.record(&span, &sample(Some(StopReason::ToolCalls), true, 40));
        record_failed_sample_on_turn_span(
            &span,
            fuigo_sampler::SamplingErrorKind::MaxTokensTruncation,
        );
        let f = fields.lock().unwrap();
        assert_eq!(
            f.strs.get("stop_reason").map(String::as_str),
            Some(StopReason::ToolCalls.as_str())
        );
        assert_eq!(f.bools.get("response.has_tool_call"), Some(&true));
        assert_eq!(f.i64s.get("output_tokens"), Some(&40));
        assert_eq!(
            f.strs.get("last_sample.stop_reason").map(String::as_str),
            Some(StopReason::Length.as_str())
        );
        assert_eq!(f.bools.get("last_sample.has_tool_call"), Some(&false));
        assert_eq!(f.i64s.get("last_sample.output_tokens"), Some(&0));
    }
    /// `error` / `unreported` sentinels overwrite; no stale previous-sample value survives.
    #[test]
    fn non_length_failure_and_unreported_stop_reason_overwrite_last_sample() {
        let (fields, _guard) = capture();
        let span = turn_span();
        let mut totals = TurnSpanTotals::default();
        totals.record(&span, &sample(Some(StopReason::ToolCalls), true, 40));
        record_failed_sample_on_turn_span(&span, fuigo_sampler::SamplingErrorKind::Api);
        assert_eq!(
            fields
                .lock()
                .unwrap()
                .strs
                .get("last_sample.stop_reason")
                .map(String::as_str),
            Some(super::LAST_SAMPLE_STOP_REASON_ERROR)
        );
        totals.record(&span, &sample(None, true, 3));
        let f = fields.lock().unwrap();
        assert_eq!(
            f.strs.get("last_sample.stop_reason").map(String::as_str),
            Some(super::LAST_SAMPLE_STOP_REASON_UNREPORTED)
        );
        assert_eq!(f.bools.get("last_sample.has_tool_call"), Some(&true));
        assert_eq!(f.i64s.get("last_sample.output_tokens"), Some(&3));
    }
}

// Parallel searches count as one round. General workflows retain their tools
// until the final slot; an uncapped memory-only task still has bounded recall.
fn should_finalize_memory_recall(
    rounds: usize,
    turn: usize,
    limit: Option<usize>,
    recall_only: bool,
) -> bool {
    rounds > 0 && ((recall_only && rounds >= 2) || limit.is_some_and(|limit| turn >= limit))
}

#[cfg(test)]
mod recall_finalization_tests {
    use super::should_finalize_memory_recall as finalizing;
    #[test]
    fn reserves_final_slot_without_extending_limit() {
        assert!(!finalizing(0, 1, Some(1), true));
        assert!(finalizing(1, 2, Some(2), false));
        assert!(finalizing(3, 4, Some(4), false));
    }
    #[test]
    fn caps_memory_only_rounds_without_ending_general_work() {
        assert!(!finalizing(1, 2, None, true));
        assert!(finalizing(2, 3, None, true));
        assert!(!finalizing(2, 3, None, false));
        assert!(!finalizing(0, 4, Some(4), false));
    }
}

impl SessionActor {
    /// Whether the session's model is an OpenAI-family model served over the Responses backend.
    /// The catalog entry decides (`model_family` or a recognized slug); an unlisted slug falls back to the slug check.
    pub(crate) fn openai_responses_profile(
        &self,
        cfg: Option<&fuigo_sampling_types::SamplingConfig>,
    ) -> bool {
        let Some(cfg) = cfg else {
            return false;
        };
        if cfg.api_backend != fuigo_sampling_types::ApiBackend::Responses {
            return false;
        }
        let models = self.models_manager.models();
        match models.values().find(|entry| entry.info.model == cfg.model) {
            Some(entry) => entry.info.is_openai_model(),
            None => crate::agent::config::is_openai_model_slug(&cfg.model),
        }
    }
}

/// Advertise `apply_patch` as a freeform (grammar-constrained `custom`) tool: the patch travels as raw text.
/// Only the Responses backend understands the marker; the JSON schema stays for the other backends.
pub(crate) fn mark_freeform_apply_patch(tools: &mut [ToolSpec]) {
    use fuigo_tools::implementations::codex::apply_patch::tool::{
        APPLY_PATCH_FREEFORM_DESCRIPTION, APPLY_PATCH_LARK_GRAMMAR,
    };
    for tool in tools.iter_mut().filter(|t| t.name == "apply_patch") {
        tool.description = Some(APPLY_PATCH_FREEFORM_DESCRIPTION.to_string());
        tool.freeform = Some(fuigo_sampling_types::FreeformFormat {
            syntax: fuigo_sampling_types::FreeformSyntax::Lark,
            definition: APPLY_PATCH_LARK_GRAMMAR.to_string(),
        });
    }
}

/// The text blocks of a prompt, joined (S1: never resource or attachment bodies).
pub(super) fn user_prompt_text(blocks: &[acp::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            acp::ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod u50_rm2_read_gate_tests {
    /// Round 2 L3: `read_gate()` carries the session's PreToolUse hook state (enabled hooks only, not any registry).
    #[tokio::test(flavor = "current_thread")]
    async fn read_gate_passes_the_session_hook_state() {
        use fuigo_hooks::event::HookEventName;
        tokio::task::LocalSet::new()
            .run_until(async {
                let (gateway_tx, _gateway_rx) = tokio::sync::mpsc::unbounded_channel();
                let (persistence_tx, _persistence_rx) = tokio::sync::mpsc::unbounded_channel();
                let actor = crate::session::acp_session::support::create_test_actor(
                    0,
                    256_000,
                    85,
                    gateway_tx,
                    persistence_tx,
                )
                .await;
                assert!(!actor.read_gate().await.hook_may_ask);
                *actor.hook_registry.borrow_mut() = Some(std::sync::Arc::new(
                    fuigo_hooks::discovery::HookRegistry::default(),
                ));
                assert!(
                    !actor.read_gate().await.hook_may_ask,
                    "a registry with no PreToolUse hook"
                );
                // Round 3 #4: a registry holding only an enabled Stop hook does not keep a waived `@file` ask.
                let spec = |event: HookEventName| fuigo_hooks::config::HookSpec {
                    name: format!("test/u50-rm2-{event:?}"),
                    event,
                    handler_type: fuigo_hooks::config::HandlerType::Command,
                    configured_matcher: None,
                    matcher: None,
                    enabled: true,
                    command: Some(std::path::PathBuf::from("/bin/true")),
                    command_raw: Some("/bin/true".to_string()),
                    args: None,
                    shell: None,
                    url: None,
                    url_raw: None,
                    timeout_ms: 5000,
                    fail_closed: false,
                    source_dir: std::path::PathBuf::from("/tmp"),
                    extra_env: std::collections::HashMap::new(),
                    layer: fuigo_hooks::config::HookProvenance::File,
                    mcp_tool: None,
                    prompt: None,
                    model: None,
                    continue_on_block: false,
                    source_file: None,
                    folder: None,
                };
                let mut stop_only = fuigo_hooks::discovery::HookRegistry::default();
                stop_only.append_specs(vec![spec(HookEventName::Stop)]);
                assert!(stop_only.has_enabled_hooks_for_canonical(HookEventName::Stop));
                *actor.hook_registry.borrow_mut() = Some(std::sync::Arc::new(stop_only));
                assert!(
                    !actor.read_gate().await.hook_may_ask,
                    "a Stop-only registry"
                );
                let mut pre_tool = fuigo_hooks::discovery::HookRegistry::default();
                pre_tool.append_specs(vec![spec(HookEventName::PreToolUse)]);
                *actor.hook_registry.borrow_mut() = Some(std::sync::Arc::new(pre_tool));
                assert!(
                    actor.read_gate().await.hook_may_ask,
                    "an enabled PreToolUse hook"
                );
                // Round-3 R3-7: only a matcher that fires on read_file keeps the ask.
                let matched = |pattern: &str| {
                    let mut registry = fuigo_hooks::discovery::HookRegistry::default();
                    let mut hook = spec(HookEventName::PreToolUse);
                    hook.matcher = Some(fuigo_hooks::matcher::HookMatcher::new(pattern).unwrap());
                    registry.append_specs(vec![hook]);
                    std::sync::Arc::new(registry)
                };
                *actor.hook_registry.borrow_mut() = Some(matched("Bash"));
                assert!(!actor.read_gate().await.hook_may_ask, "a Bash-only matcher");
                // Round-4 M3: `hashline_read` (the hashline toolset's read tool) is the read tool too.
                for pattern in ["read_file", "Read", "*", "hashline_read"] {
                    *actor.hook_registry.borrow_mut() = Some(matched(pattern));
                    assert!(actor.read_gate().await.hook_may_ask, "{pattern}");
                }
                *actor.hook_registry.borrow_mut() = None;
                let group = |matcher: Option<&str>, ids: &[&str]| {
                    vec![crate::extensions::hooks::ClientHookGroup {
                        matcher: matcher
                            .map(|m| fuigo_hooks::matcher::HookMatcher::new(m).unwrap()),
                        callback_ids: ids.iter().map(|id| id.to_string()).collect(),
                        timeout: None,
                    }]
                };
                for (matcher, ids, asks) in [
                    (Some("run_terminal_command"), &["cb_0"][..], false),
                    (None, &[][..], false),
                    (Some("read_file"), &["cb_0"][..], true),
                    (Some("hashline_read"), &["cb_0"][..], true),
                    (None, &["cb_0"][..], true),
                ] {
                    actor
                        .client_hooks
                        .borrow_mut()
                        .insert(HookEventName::PreToolUse, group(matcher, ids));
                    assert_eq!(
                        actor.read_gate().await.hook_may_ask,
                        asks,
                        "{matcher:?} {ids:?}"
                    );
                }
            })
            .await;
    }
}
