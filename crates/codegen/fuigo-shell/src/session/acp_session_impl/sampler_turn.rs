//! Sampler-turn pipeline for `SessionActor`: tool definitions, model auth facts/gates and retry, and sampler config reconstruction.
//! It also covers sampling-failure recovery and per-response usage recording.

use super::*;
use crate::auth::backend::{ActiveAuthBackend, AuthBackend};
use fuigo_sampler::retry::StepSends;
use fuigo_sampling_types::OutputRetries;
use fuigo_telemetry::region;
use fuigo_telemetry::region::Parent;

const CLASSIFIER_REQUEST_TOKEN_RESERVE: u64 = 16_384;

fn classifier_request_fits_context(input_tokens: u64, context_window: u64) -> bool {
    input_tokens <= context_window.saturating_sub(CLASSIFIER_REQUEST_TOKEN_RESERVE)
}

/// Per-prompt cap on the Length tool-call salvage streak. Matches the agent implementation's `MAX_RETRY_ITERATIONS`.
pub(super) const MAX_OUTPUT_TOKEN_LIMIT_RETRIES: u32 = 5;

/// Resubmits per sampling step: automates the manual "Continue" that revives dead sessions.
pub(super) const MAX_TRANSIENT_TURN_RETRIES: u32 = 3;

/// Cumulative resubmit cap for the whole prompt.
/// Long agentic prompts re-earn the per-step budget every successful sample, so without this a partial outage multiplies retries by round count.
/// It is prompt-scoped (an actor `Cell`, not a turn-loop local).
/// Auto-recovery, stop-hook continuations, and the goal loop re-enter `process_conversation_turn` within one prompt and would reset a local.
pub(super) const MAX_TRANSIENT_RETRIES_PER_PROMPT: u32 = 10;

/// Wall-clock budget per recovery episode (first transient failure after a success until the next success).
/// This bounds how many idle stalls can stack up: each stalled attempt burns a full idle-detector cycle before it even fails.
pub(super) const MAX_TRANSIENT_RETRY_WINDOW: std::time::Duration =
    std::time::Duration::from_secs(10 * 60);

/// Turn-loop retry state for the transient arm.
/// The window is evaluated at failure time (`tokio::time::Instant` so paused-clock tests can drive it).
#[derive(Clone, Debug)]
pub(crate) struct TransientRetryState {
    /// Resubmits used this sampling step (resets on success/compaction).
    pub(crate) step_attempts: u32,
    /// Resubmits used across the whole prompt (never resets mid-prompt).
    pub(crate) prompt_attempts: u32,
    /// First transient failure of the current recovery episode (`None` until one happens; cleared on success).
    pub(crate) episode_start: Option<tokio::time::Instant>,
    /// Spawn-resolved kill switch (foreground root sessions only).
    pub(crate) enabled: bool,
    /// Sends this model call has made so far (the sampler's own resends included); the sampler counts them against its budget.
    pub(crate) sends_used: u32,
    pub(crate) output_retries: Arc<OutputRetries>,
    /// `FUIGO_MAX_RETRIES` as the sampler resolves it: the most sends one model call may make, whichever layer resends.
    pub(crate) send_cap: u32,
    /// When this model call made its first send, kept across its resubmits: the sampler's resend window starts here.
    pub(crate) first_send_at: Option<tokio::time::Instant>,
}

/// Ceiling shown to the user (`Retrying (N/M)`): attempts used this step plus whatever further attempts both remaining budgets allow.
pub(super) fn transient_display_ceiling(step_attempts: u32, prompt_attempts: u32) -> u32 {
    step_attempts
        + MAX_TRANSIENT_TURN_RETRIES
            .saturating_sub(step_attempts)
            .min(MAX_TRANSIENT_RETRIES_PER_PROMPT.saturating_sub(prompt_attempts))
}

impl TransientRetryState {
    fn budget_remaining(&self, attempts_made: u32) -> bool {
        self.step_attempts < MAX_TRANSIENT_TURN_RETRIES
            && self.prompt_attempts < MAX_TRANSIENT_RETRIES_PER_PROMPT
            && attempts_made < self.send_cap
            && self
                .episode_start
                .is_none_or(|s| s.elapsed() < MAX_TRANSIENT_RETRY_WINDOW)
    }
}

/// Slower than the sampler's ladder (already spent).
/// Jittered at the sleep site: idle timeouts skip the sampler's jitter and fire in lockstep.
pub(super) const TRANSIENT_TURN_RETRY_BACKOFF: [std::time::Duration; 3] = [
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(10),
    std::time::Duration::from_secs(30),
];

const _: () = assert!(MAX_TRANSIENT_TURN_RETRIES as usize == TRANSIENT_TURN_RETRY_BACKOFF.len());

/// Delay before resubmit `attempts_used + 1`, clamped to the last rung.
pub(super) fn transient_backoff_delay(attempts_used: u32) -> std::time::Duration {
    TRANSIENT_TURN_RETRY_BACKOFF[usize::min(
        attempts_used as usize,
        TRANSIENT_TURN_RETRY_BACKOFF.len() - 1,
    )]
}

fn provider_vetoed(error: &fuigo_sampler::SamplingErrorInfo) -> bool {
    fuigo_sampling_types::error::provider_forbids_resubmit(
        error.should_retry,
        error.error_code.as_ref(),
    )
}

fn resubmit_vetoed(error: &fuigo_sampler::SamplingErrorInfo) -> bool {
    error.upstream().classification().is_terminal()
        || provider_vetoed(error)
        || error.kind == fuigo_sampler::SamplingErrorKind::Cancelled
        // Bounded refusals already spent their attempts before recovery can restart the turn.
        || fuigo_sampling_types::refusal::bounded_attempts(&error.upstream()).is_some()
        || fuigo_sampling_types::is_context_length_error(&error.message)
        || error
            .error_code
            .as_ref()
            .is_some_and(fuigo_sampling_types::ApiErrorCode::is_size_overflow)
        || matches!(
            error.error_code,
            Some(fuigo_sampling_types::ApiErrorCode::InvalidImage)
        )
}

/// Stream stalls, transport errors, retryable 5xx.
pub(super) fn transient_retry_eligible(error: &fuigo_sampler::SamplingErrorInfo) -> bool {
    use fuigo_sampler::SamplingErrorKind;
    if resubmit_vetoed(error) {
        return false;
    }
    match error.kind {
        // `clone_error` erases reqwest retryability, so all Http kinds retry here (bounded)
        SamplingErrorKind::IdleTimeout | SamplingErrorKind::Http => true,
        // The canonical retryable-status rule; 429 is excluded explicitly because it classifies as `RateLimited`
        SamplingErrorKind::Api => error.status_code.is_some_and(|status| {
            status != 429
                && reqwest::StatusCode::from_u16(status)
                    .is_ok_and(fuigo_sampling_types::is_retryable_api_status)
        }),
        SamplingErrorKind::Auth
        | SamplingErrorKind::ChatgptRouteClosed
        | SamplingErrorKind::ChatgptSignInRefused
        | SamplingErrorKind::Serialization
        | SamplingErrorKind::RateLimited
        | SamplingErrorKind::EmptyResponse
        | SamplingErrorKind::MaxTokensTruncation
        | SamplingErrorKind::DoomLoopDetected
        | SamplingErrorKind::Cancelled => false,
    }
}

/// Injected once per Length tool-call salvage streak so the model knows its output was cut mid-turn.
/// The text-continuation path injects `length_salvage::LENGTH_CONTINUE_REMINDER_BODY` instead.
pub(super) const OUTPUT_TOKEN_LIMIT_REMINDER: &str = "Your response was cut off because it exceeded the output token limit. \
     Please break your work into smaller pieces. Continue from where you left off.";

/// The answer to the last call of an answer the provider cut. Its input may be half of what the model meant to send, so it never runs.
pub(super) const CUT_CALL_RESULT: &str = "The answer was cut off by the output length limit, so this step may be incomplete. \
     It was not run and nothing was changed. Do it again in smaller parts, for example write a long file in several steps.";
/// As [`CUT_CALL_RESULT`], for an answer the provider's content filter cut.
pub(super) const CUT_BY_FILTER_CALL_RESULT: &str = "The provider's content filter cut the answer off, so this step may be incomplete. \
     It was not run and nothing was changed.";

/// Consecutive cut tool-call samples within one prompt.
/// Each salvage grows the context, so under a hard window cap an unbounded streak could loop forever once compaction stops freeing room.
/// Past the cap the turn fails like it did before salvage existed.
#[derive(Default)]
pub(super) struct LengthSalvageStreak {
    consecutive: u32,
}

/// What the turn loop does with a completed sample, per the salvage streak.
#[derive(Debug)]
pub(super) enum LengthSalvageAction {
    /// Not a Length-salvaged tool-call sample; the streak resets.
    NotSalvage,
    /// Execute the salvaged calls but the last, which is answered instead.
    /// `inject_reminder` is set on the first salvage of a streak (the reminder stays in context afterwards).
    Proceed { inject_reminder: bool },
    /// The streak exceeded [`MAX_OUTPUT_TOKEN_LIMIT_RETRIES`]; fail the turn.
    Exhausted,
}

impl LengthSalvageStreak {
    pub(super) fn on_sample(&mut self, length_with_tool_calls: bool) -> LengthSalvageAction {
        if !length_with_tool_calls {
            self.consecutive = 0;
            return LengthSalvageAction::NotSalvage;
        }
        self.consecutive += 1;
        if self.consecutive > MAX_OUTPUT_TOKEN_LIMIT_RETRIES {
            LengthSalvageAction::Exhausted
        } else {
            LengthSalvageAction::Proceed {
                inject_reminder: self.consecutive == 1,
            }
        }
    }
}

/// Auth-failure detector for tool errors.
/// Matches strictly on HTTP 401 when the error carries a structured status code, mirroring `SamplingError::is_auth_error` in fuigo-sampling-types.
/// 403 is deliberately excluded because it means "authenticated but forbidden" (content-safety blocks, ZDR-gated requests, remote settings gates).
/// A token refresh there would be a no-op and would show the client a spurious auth_required teardown.
///
/// String fallbacks remain for tools that report auth failures without going through the structured `HttpFailure` path.
/// Examples: JSON-only `invalid_token` payloads, BYOK key-validation messages.
pub(super) fn is_auth_tool_error(err: &fuigo_tool_runtime::ToolError) -> bool {
    // When the error carries a structured HTTP status code in details, trust it as the authoritative signal
    // This replaces the legacy `HttpFailure { status, .. }` variant matching.
    if let Some(details) = &err.details
        && let Some(status) = details
            .get(HTTP_STATUS_DETAILS_KEY)
            .and_then(|s| s.as_u64())
    {
        return status == 401;
    }
    // String fallback for errors without structured status (e.g. BYOK key-validation messages, OAuth `invalid_token` payloads).
    let lower = err.to_string().to_ascii_lowercase();
    lower.contains("unauthorized")
        || lower.contains("invalid api key")
        || lower.contains("invalid_token")
}

/// P42: turn error type for a 401 caused by withholding the session token from a destination that may not
/// receive it. Deliberately not `auth`: the client raises its re-auth prompt off `auth`, and logging in again
/// cannot fix a destination the session token may not go to.
pub(crate) const SESSION_WITHHELD_ERROR_TYPE: &str =
    crate::extensions::notification::AUTH_DESTINATION_REFUSED_ERROR_TYPE;

/// Gate inputs bundled with the composed decision so the 401-recovery log can report the components.
#[derive(Clone, Copy)]
struct SessionTokenAuthGate {
    is_session_based: bool,
    model_byok: crate::agent::auth_method::ModelByok,
    /// Whether the destination may receive the session token at all.
    /// P42: decided by `session_delivery::session_may_reach` (`AuthBackend::may_receive_session`), the one session-delivery predicate.
    /// It bounds `NotByok` and `Unknown` alike; it used to be the broad host-only `is_fuigo_api_url`, which admits cleartext, any port and every loopback URL.
    destination_may_receive_session: bool,
}

impl SessionTokenAuthGate {
    /// Single place `is_session_based` / `destination_may_receive_session` are derived, so all call sites assemble the gate identically.
    fn new(
        auth_method_id: Option<&acp::AuthMethodId>,
        model_byok: crate::agent::auth_method::ModelByok,
        base_url: &str,
    ) -> Self {
        Self {
            // `None` (pre-`authenticate`) classifies as non-session-based, so the gate stays inactive until a method is selected
            is_session_based: auth_method_id
                .is_some_and(crate::agent::auth_method::is_session_based_method),
            model_byok,
            destination_may_receive_session: crate::auth::session_delivery::session_may_reach(
                base_url,
            ),
        }
    }

    fn active(self) -> bool {
        crate::agent::auth_method::session_token_auth_gate(
            self.is_session_based,
            self.model_byok,
            self.destination_may_receive_session,
        )
    }
}

/// Run a tool call; on an auth-shaped failure, attempt recovery via `AuthManager` and one retry.
/// When `shared_recovery` is `Some`, concurrent 401s in the same batch deduplicate via `OnceCell::get_or_init`.
pub(super) async fn call_with_auth_retry<F, Fut>(
    auth_manager: Option<&std::sync::Arc<crate::auth::AuthManager>>,
    shared_recovery: Option<&tokio::sync::OnceCell<bool>>,
    tool_name: &str,
    mut call: F,
) -> Result<fuigo_tools::types::output::ToolRunResult, fuigo_tool_runtime::ToolError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<
            Output = Result<
                fuigo_tools::types::output::ToolRunResult,
                fuigo_tool_runtime::ToolError,
            >,
        >,
{
    let result = call().await;
    let Err(ref err) = result else { return result };
    if std::error::Error::source(err)
        .is_some_and(|source| source.is::<fuigo_mcp::servers::McpToolFailure>())
        || !is_auth_tool_error(err)
    {
        return result;
    }
    let Some(am) = auth_manager else {
        return result;
    };
    // Tool-call 401s show up as tool errors, not the ReAuthRequired banner
    let src = crate::auth::recovery::RecoverySource::Background;
    let recovered = match shared_recovery {
        Some(cell) => *cell.get_or_init(|| am.try_recover_unauthorized(src)).await,
        None => am.try_recover_unauthorized(src).await,
    };
    if recovered {
        tracing::info!(
            tool = tool_name,
            "auth recovery: tool 401, recovered, retrying"
        );
        call().await
    } else {
        tracing::warn!(tool = tool_name, "auth recovery: tool 401, refresh failed");
        fuigo_telemetry::unified_log::warn(
            "auth recovery: tool 401, refresh failed",
            None,
            Some(serde_json::json!({ "tool": tool_name })),
        );
        result
    }
}

const STREAM_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamDrainOutcome {
    Acknowledged,
    TimedOut,
    Revoked,
}

async fn stream_drain_outcome(rx: tokio::sync::oneshot::Receiver<()>) -> StreamDrainOutcome {
    match tokio::time::timeout(STREAM_DRAIN_TIMEOUT, rx).await {
        Ok(Ok(())) => StreamDrainOutcome::Acknowledged,
        Ok(Err(_)) => StreamDrainOutcome::Revoked,
        Err(_) => StreamDrainOutcome::TimedOut,
    }
}

fn error_after_stream_drain(
    outcome: StreamDrainOutcome,
    original: fuigo_sampler::SamplingErrorInfo,
) -> fuigo_sampler::SamplingErrorInfo {
    if outcome == StreamDrainOutcome::Revoked {
        revoked_sampling_info()
    } else {
        original
    }
}

/// A turn request that ended in failure, with the model calls the sampler made for it.
pub(super) struct FailedSubmission {
    info: fuigo_sampler::SamplingErrorInfo,
    attempts: u32,
}

fn revoked_sampling_info() -> fuigo_sampler::SamplingErrorInfo {
    fuigo_sampler::SamplingErrorInfo {
        // A revocation is a cancellation, not an upstream failure; typed so a client that still sees it reads `error_kind: cancelled`
        kind: fuigo_sampler::SamplingErrorKind::Cancelled,
        status_code: None,
        message: "sampling result revoked by turn cancellation or rewind".to_string(),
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

impl SessionActor {
    pub(super) async fn prepare_tool_definitions_timed(&self) -> (Vec<ToolDefinition>, u64) {
        let mcp_wait_start = std::time::Instant::now();
        match self.mcp_strategy.get() {
            McpInitStrategy::Blocking => {
                if !self.mcp_state.lock().await.is_initialized() {
                    tracing::info!(
                        "Blocking strategy: waiting for MCP initialization before first prompt..."
                    );
                    self.wait_for_mcp_initialized().await;
                }
            }
            McpInitStrategy::Progressive => {}
        }
        let mcp_wait_ms = mcp_wait_start.elapsed().as_millis() as u64;

        let defs = self.prepare_tool_definitions_inner().await;
        (defs, mcp_wait_ms)
    }

    pub(super) async fn prepare_tool_definitions(&self) -> Vec<ToolDefinition> {
        self.prepare_tool_definitions_timed().await.0
    }

    /// The exact tool specs a turn sends before its structured-output append.
    /// Shared with `SnapshotToolDefinitions` so verbatim mirrors preserve the parent schema.
    pub(crate) fn turn_base_tool_specs(&self, defs: &[ToolDefinition]) -> Vec<ToolSpec> {
        let backend_search_active = self.hosted_web_search_active();
        let tools = defs
            .iter()
            .filter(|td| !backend_search_active || td.function.name != "web_search")
            .cloned()
            .map(ToolSpec::from)
            .collect();
        self.present_tool_specs(tools)
    }

    pub(crate) fn present_tool_specs(&self, mut tools: Vec<ToolSpec>) -> Vec<ToolSpec> {
        crate::session::tool_presentation::present(
            &mut tools,
            matches!(
                self.tool_metadata_snapshot
                    .lock()
                    .unwrap()
                    .native_presentation
                    .mode()
                    .as_str(),
                "compact" | "adaptive"
            ),
        );
        tools
    }

    /// The tool specs a main-turn request starts from: the verbatim fork mirror or the presented base list, child-projected for subagents.
    /// The turn loop then applies per-step restrictions (recall, finalization, structured output) and adaptive projection.
    pub(crate) fn main_turn_tool_specs(&self, defs: &[ToolDefinition]) -> Vec<ToolSpec> {
        if let Some(ref override_tools) = self.forked_tool_override {
            let bridge = self.agent.borrow().tool_bridge().clone();
            let mut tools = child_tool_projection::child_safe_tool_specs(
                override_tools.clone(),
                child_tool_projection::ChildToolProjection::VerbatimMirror,
                |name| bridge.tool_kind(name),
            );
            if self.startup_hints.is_subagent {
                tools.retain(|spec| defs.iter().any(|d| d.function.name == spec.name));
                crate::agent::subagent::strip_ask_user_question_tool(&mut tools);
                crate::agent::subagent::strip_workflow_tool(&mut tools);
            }
            self.present_tool_specs(tools)
        } else {
            let tools = self.turn_base_tool_specs(defs);
            if self.startup_hints.is_subagent {
                let bridge = self.agent.borrow().tool_bridge().clone();
                child_tool_projection::child_safe_tool_specs(
                    tools,
                    child_tool_projection::ChildToolProjection::Rebuilt,
                    |name| bridge.tool_kind(name),
                )
            } else {
                tools
            }
        }
    }

    /// Native media tools in `tools` that adaptive presentation may defer, keyed to their schema fingerprint.
    /// Host delivery tools are never deferred.
    pub(crate) fn adaptive_deferred_native(
        &self,
        tools: &[ToolSpec],
    ) -> std::collections::BTreeMap<String, String> {
        use fuigo_tools::types::tool::ToolKind;
        tools
            .iter()
            .filter(|tool| {
                !self.delivery_tools.borrow().contains(&tool.name)
                    && matches!(
                        self.agent.borrow().tool_bridge().tool_kind(&tool.name),
                        Some(
                            ToolKind::ImageGen
                                | ToolKind::VideoGen
                                | ToolKind::ImageToVideo
                                | ToolKind::ReferenceToVideo
                        )
                    )
            })
            .map(|tool| {
                (
                    tool.name.clone(),
                    crate::session::tool_presentation::fingerprint(tool),
                )
            })
            .collect()
    }

    /// Function tools for a cache-aligned side call (turn summary, recap, `/btw`, compaction).
    /// Replays exactly the list the last main-turn request sent, after fork mirroring, child projection, per-step restrictions and presentation.
    /// The side call's tool prefix is then byte-identical and rides the prompt cache.
    /// Before this actor has sent one (fresh load, or right after a model or agent switch), previews what the next main turn would advertise without mutating presentation state.
    /// Hosted tools are deliberately not replayed: they run server-side, so callers keep resolving them live against the active cutoff.
    pub(crate) async fn side_call_tool_specs(&self) -> Vec<ToolSpec> {
        let sent = self.last_sent_tool_specs.borrow().clone();
        if let Some(sent) = sent {
            return sent;
        }
        let tools = self.main_turn_tool_specs(&self.prepare_tool_definitions().await);
        if self
            .tool_metadata_snapshot
            .lock()
            .unwrap()
            .native_presentation
            .mode()
            != "adaptive"
        {
            return tools;
        }
        let deferred: std::collections::BTreeSet<String> =
            self.adaptive_deferred_native(&tools).into_keys().collect();
        let enabled = tools.iter().any(|tool| tool.name == "search_tool");
        self.tool_metadata_snapshot
            .lock()
            .unwrap()
            .native_presentation
            .preview(tools, &deferred, enabled)
    }

    /// Hosted tools with overrides applied, plus the applied overrides to echo, in one pass.
    fn resolve_hosted(
        &self,
    ) -> (
        Vec<fuigo_sampling_types::HostedTool>,
        fuigo_sampling_types::ToolOverrides,
    ) {
        let mut tools = self.agent.borrow().hosted_tools().to_vec();
        let applied = fuigo_sampling_types::apply_tool_overrides(
            &mut tools,
            self.tool_overrides.borrow().as_ref(),
        );
        (tools, applied)
    }

    /// Ungated. Prefer [`Self::hosted_tools_for_turn`], which folds in the backend-search gate.
    pub(crate) fn effective_hosted_tools(&self) -> Vec<fuigo_sampling_types::HostedTool> {
        self.resolve_hosted().0
    }

    pub(crate) fn hosted_tools_for_turn(&self) -> Vec<fuigo_sampling_types::HostedTool> {
        if self.backend_search_active() {
            self.effective_hosted_tools()
        } else {
            Vec::new()
        }
    }

    /// [`Self::hosted_tools_for_turn`] plus the programmatic-tool-calling runtime when the model opted in.
    /// Agent turns only: compaction, recap and side calls carry no client tools for a program to call.
    pub(crate) fn hosted_tools_for_agent_turn(&self) -> Vec<fuigo_sampling_types::HostedTool> {
        let mut tools = self.hosted_tools_for_turn();
        let ptc = fuigo_sampling_types::HostedTool::ProgrammaticToolCalling;
        if self.programmatic_tool_calling.get()
            && self
                .agent
                .borrow()
                .definition()
                .permits_hosted(ptc.wire_name())
        {
            tools.push(ptc);
        }
        tools
    }

    /// The applied overrides to echo, or `None` when backend search is off.
    pub(crate) fn effective_tool_overrides(&self) -> Option<fuigo_sampling_types::ToolOverrides> {
        if !self.backend_search_active() {
            return None;
        }
        let applied = self.resolve_hosted().1;
        (!applied.is_empty()).then_some(applied)
    }

    pub(super) fn hosted_web_search_active(&self) -> bool {
        self.backend_search_active()
            && self
                .agent
                .borrow()
                .hosted_tools()
                .iter()
                .any(|tool| matches!(tool, fuigo_sampling_types::HostedTool::WebSearch { .. }))
    }

    pub(crate) fn backend_search_active(&self) -> bool {
        self.agent.borrow().backend_search_enabled() && self.supports_backend_search.get()
    }

    /// Set the per-turn override and emit it before any turn runs, so a subagent spawned this turn inherits it.
    pub(crate) fn set_tool_overrides(&self, overrides: fuigo_sampling_types::ToolOverrides) {
        *self.tool_overrides.borrow_mut() = Some(overrides);
        self.emit_resolved_tool_overrides();
    }

    /// Fold a per-turn update at promotion: an object sets, `null` clears to the seed, absent leaves.
    pub(crate) fn apply_tool_overrides_update(
        &self,
        update: Option<fuigo_sampling_types::ToolOverridesUpdate>,
    ) {
        let Some(update) = update else { return };
        {
            let mut slot = self.tool_overrides.borrow_mut();
            *slot = update.apply(slot.take());
        }
        self.emit_resolved_tool_overrides();
    }

    /// Store this session's cutoff in the cell a subagent spawn reads.
    /// Not gated on backend search, so a bounded parent bounds a searching child even if it isn't searching.
    pub(crate) fn emit_resolved_tool_overrides(&self) {
        let seed = self.agent.borrow().definition().tool_overrides.clone();
        let effective = resolve_configured_cutoff(seed, self.tool_overrides.borrow().as_ref());
        self.resolved_tool_overrides
            .store((!effective.is_empty()).then(|| std::sync::Arc::new(effective)));
    }

    /// Whether the model is offered the MCP search and use tools: a server was configured at start or has arrived since.
    pub(super) async fn mcp_tools_offered(&self) -> bool {
        self.rebuild_spec
            .mcp_configured
            .load(std::sync::atomic::Ordering::Relaxed)
            || !self.mcp_state.lock().await.configs.is_empty()
    }

    pub(super) async fn prepare_tool_definitions_inner(&self) -> Vec<ToolDefinition> {
        // Clone `ToolBridge` under a *short* `agent` RefCell borrow, then await on the Arc
        // Never hold `self.agent.borrow()` across `.await`
        // Prefire runs `spawn_local` on the same LocalSet as the turn loop, so a parked borrow here would panic if turn/compact/cancel also borrowed it
        let bridge = self.agent.borrow().tool_bridge().clone();

        // Local mode: tool search is always enabled
        let mut defs = bridge.tool_definitions_builtins_only().await;
        // They only reach MCP servers: with none configured they are dead schema bytes in every request.
        let mcp_configured = &self.rebuild_spec.mcp_configured;
        if !mcp_configured.load(std::sync::atomic::Ordering::Relaxed) {
            if self.mcp_state.lock().await.configs.is_empty() {
                defs.retain(|def| {
                    !matches!(
                        bridge.tool_kind(&def.function.name),
                        Some(
                            fuigo_tools::types::tool::ToolKind::SearchTool
                                | fuigo_tools::types::tool::ToolKind::UseTool
                        )
                    )
                });
            } else {
                mcp_configured.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }

        let plan_active = self.plan_mode.lock().is_active();
        let mut defs = filter_cursor_tools_by_plan_mode(defs, plan_active);
        if self.code_mode.wants_schema() && !self.code_mode.registry_has_name(&bridge) {
            let batch = fuigo_tools::batch::definition_for(&defs);
            defs.push(batch);
        }
        let gate = self.peer_admission.gate();
        if gate.turn_tools_sealed() {
            defs.retain(|def| gate.turn_tool_approved(def));
        }
        defs
    }

    pub(super) fn model_auth_facts(&self, model_id: &str) -> crate::agent::config::ModelAuthFacts {
        self.model_auth_state(model_id).0
    }

    pub(super) fn model_auth_provider(
        &self,
        model_id: &str,
    ) -> Option<crate::auth::AuthProviderRef> {
        self.model_auth_state(model_id).1
    }

    /// Two catalog rows can share both the endpoint and wire model but bill different accounts.
    pub(super) fn invalidate_model_state(&self) {
        self.abort_turn_summary();
        crate::session::quiesce::owe(&self.session_info.id.0, |owed| owed.turn_summary = None);
        self.model_auth_memo.replace(None);
    }

    /// Reads and populates [`Self::model_auth_memo`]; a fresh `Unknown` falls back to the last definite entry (see the field's contract).
    fn model_auth_state(
        &self,
        model_id: &str,
    ) -> (
        crate::agent::config::ModelAuthFacts,
        Option<crate::auth::AuthProviderRef>,
    ) {
        use crate::agent::auth_method::ModelByok;
        use crate::session::acp_session::ModelAuthMemo;
        if let Some(memo) = self.model_auth_memo.borrow().as_ref()
            && memo.model_id == model_id
            && memo.facts.byok != ModelByok::Unknown
        {
            return (memo.facts, memo.provider.clone());
        }
        let (fresh, provider) =
            crate::agent::config::resolve_model_auth_facts_and_provider(model_id);
        if fresh.byok == ModelByok::Unknown {
            if let Some(memo) = self.model_auth_memo.borrow().as_ref()
                && memo.model_id == model_id
            {
                return (memo.facts, memo.provider.clone());
            }
            return (fresh, provider);
        }
        *self.model_auth_memo.borrow_mut() = Some(ModelAuthMemo {
            model_id: model_id.to_string(),
            facts: fresh,
            provider: provider.clone(),
        });
        (fresh, provider)
    }

    /// The single writer of a provider mint/rotation into chat-state credentials.
    async fn set_chat_api_key(&self, new_key: String, revision: u64) {
        let mut creds = self.chat_state_handle.get_credentials().await;
        if self.chat_state_handle.sampling_config_revision() == revision {
            creds.api_key = Some(new_key);
            self.chat_state_handle.update_credentials(creds);
        }
    }

    /// Pre-turn arm for a provider-backed model: mint on a cold cache, re-mint near expiry, and adopt a rotation that chat state missed.
    /// No-op when `current_key` is already the fresh cached token.
    async fn refresh_provider_token_pre_turn(
        &self,
        provider: &crate::auth::AuthProviderRef,
        current_key: Option<&str>,
        model_id: &str,
        revision: u64,
    ) {
        match provider.ensure_fresh_token(current_key).await {
            crate::auth::ProviderRefreshOutcome::Rotated(new_key) => {
                tracing::info!(
                    model = %model_id,
                    provider = %provider.name,
                    cold = current_key.is_none(),
                    "auth provider token rotated pre-turn"
                );
                self.set_chat_api_key(new_key, revision).await;
            }
            crate::auth::ProviderRefreshOutcome::Unchanged => {}
            // A genuine mint failure; the 401 arm handles the rejection.
            crate::auth::ProviderRefreshOutcome::MintFailed => {
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    provider = %provider.name,
                    model = %model_id,
                    "auth provider pre-turn refresh failed"
                );
                fuigo_telemetry::unified_log::warn(
                    "auth provider pre-turn refresh failed",
                    Some(self.session_info.id.0.as_ref()),
                    Some(serde_json::json!({
                        "provider": provider.name,
                        "model": model_id,
                        "cold": current_key.is_none(),
                    })),
                );
            }
            // Unusable provider: already warned once, no per-turn breadcrumb.
            crate::auth::ProviderRefreshOutcome::Unusable => {}
        }
    }

    /// 401 arm for a provider-backed model: re-run the helper once and resubmit.
    /// A missing key means the cold mint failed and the request went out unauthenticated, so mint instead.
    /// Returns `false` when the fresh-mint guard blocked the re-run or the helper failed; the 401 then becomes a terminal error.
    async fn try_provider_401_recovery(&self, provider: &crate::auth::AuthProviderRef) -> bool {
        let revision = self.chat_state_handle.sampling_config_revision();
        let rejected_key = self.chat_state_handle.get_credentials().await.api_key;
        let recovered = match rejected_key {
            Some(ref rejected_key) => provider.recover_rejected_token(rejected_key).await,
            None => provider.ensure_fresh_token(None).await.rotated(),
        };
        let Some(new_key) = recovered else {
            tracing::warn!(
                session_id = %self.session_info.id.0,
                provider = %provider.name,
                "auth recovery: sampler 401, provider re-mint declined or failed"
            );
            fuigo_telemetry::unified_log::warn(
                "auth recovery: sampler 401, provider re-mint declined or failed",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({ "provider": provider.name })),
            );
            return false;
        };
        tracing::info!(
            session_id = %self.session_info.id.0,
            provider = %provider.name,
            "auth recovery: sampler 401, auth provider re-mint, retrying"
        );
        fuigo_telemetry::unified_log::info(
            "auth recovery: sampler 401, auth provider re-mint, retrying",
            Some(self.session_info.id.0.as_ref()),
            None,
        );
        self.set_chat_api_key(new_key, revision).await;
        true
    }

    /// Gate inputs for `model_id` routed to `base_url`.
    /// See [`crate::agent::auth_method::session_token_auth_gate`] for the rationale.
    /// `base_url` bounds the session token, whatever the BYOK status, to destinations that may receive it.
    fn auth_gate(&self, model_id: &str, base_url: &str) -> SessionTokenAuthGate {
        let byok = self.model_auth_facts(model_id).byok;
        let auth_method = self.auth_method_id.load();
        SessionTokenAuthGate::new(auth_method.as_deref(), byok, base_url)
    }

    /// Emit a unified-log breadcrumb whenever the session-token refresh gate sees an **`Unknown`** per-model BYOK status on a session-based method.
    /// That condition used to silently demote live sessions to stale-token 401s.
    /// The uploaded per-turn unified log then shows whether the destination check kept refresh active or withheld it.
    /// That is visible per session even when server-side metrics only show the aggregate 401.
    /// No-op for a definite `Byok`/`NotByok`, so steady-state turns stay quiet.
    /// A burst of these is itself the signal that `Unknown` is being hit in the field.
    fn log_auth_gate_unknown(&self, site: &str, gate: SessionTokenAuthGate, base_url: &str) {
        use crate::agent::auth_method::ModelByok;
        if gate.model_byok != ModelByok::Unknown || !gate.is_session_based {
            return;
        }
        let refresh_active = gate.active();
        let ctx = serde_json::json!({
            "site": site,
            "model_byok": gate.model_byok.as_str(),
            "is_session_based": gate.is_session_based,
            "destination_may_receive_session": gate.destination_may_receive_session,
            // Kept for existing log queries; since P42 it carries the strict delivery predicate.
            "endpoint_is_first_party": gate.destination_may_receive_session,
            "refresh_active": refresh_active,
            "base_url": base_url,
        });
        let sid = Some(self.session_info.id.0.as_ref());
        if refresh_active {
            fuigo_telemetry::unified_log::info(
                "auth gate: Unknown BYOK on a destination that may receive the session — session-token refresh kept active",
                sid,
                Some(ctx),
            );
        } else {
            fuigo_telemetry::unified_log::warn(
                "auth gate: Unknown BYOK on a destination that may not receive the session — refresh withheld (may surface 401)",
                sid,
                Some(ctx),
            );
        }
    }

    /// Reconstruct a full `SamplerConfig` (with credentials) by combining the actor's `SamplingConfig` and `Credentials`.
    /// Folds in the URL-derived headers (cli-chat-proxy auth, the staging auth header) so the sampler crate stays URL-agnostic.
    pub(super) async fn reconstruct_full_config(&self, role: CallRole) -> SamplingConfig {
        let cfg = self
            .chat_state_handle
            .get_sampling_config()
            .await
            .unwrap_or_else(|| fuigo_sampling_types::SamplingConfig {
                base_url: String::new(),
                model: String::new(),
                max_completion_tokens: None,
                temperature: None,
                top_p: None,
                max_retries: None,
                api_backend: Default::default(),
                extra_headers: Default::default(),
                query_params: Default::default(),
                env_http_headers: Default::default(),
                context_window: std::num::NonZeroU64::new(256_000).unwrap(),
                max_request_bytes: None,
                reasoning_effort: None,
                stream_tool_calls: None,
                mtls_cert_dir: None,
                prompt_cache_ttl: None,
                rate_limit_retry_threshold: None,
                reasoning_summary: None,
            });
        let creds = self.chat_state_handle.get_credentials().await;
        self.reconstruct_full_config_from(cfg, creds, role, self.compaction.threshold(), None)
            .await
    }

    pub(in crate::session) async fn reconstruct_full_config_from(
        &self,
        cfg: fuigo_sampling_types::SamplingConfig,
        creds: fuigo_chat_state::Credentials,
        role: CallRole,
        threshold: u8,
        switch_target: Option<(&SamplingConfig, crate::agent::auth_method::ModelByok)>,
    ) -> SamplingConfig {
        #[allow(clippy::items_after_statements)]
        #[derive(Debug)]
        struct TraceContextInjector;
        impl fuigo_sampler::HeaderInjector for TraceContextInjector {
            fn inject(&self, headers: &mut reqwest::header::HeaderMap) {
                if let Some(tp) = fuigo_file_utils::trace_context::current_traceparent()
                    && let Ok(v) = reqwest::header::HeaderValue::from_str(&tp)
                {
                    headers.insert("traceparent", v);
                }
            }
        }

        use crate::agent::config::ModelAuthFacts;
        use crate::auth::subscription::inference::{inherit, selected_for_endpoint, turn_provider};
        let (model_facts, selected_provider) = if let Some((target, byok)) = switch_target {
            (
                ModelAuthFacts {
                    byok,
                    auth_scheme: target.auth_scheme,
                },
                None,
            )
        } else {
            let (mut facts, provider) = self.model_auth_state(&cfg.model);
            let by_endpoint = selected_for_endpoint(&cfg.model, &cfg.base_url);
            if by_endpoint.is_some() {
                facts.byok = crate::agent::auth_method::ModelByok::Byok;
            }
            (facts, turn_provider(by_endpoint, provider))
        };
        let target = switch_target.map(|(config, _)| config);
        // Gate on the stable session classifier, not `creds.auth_type`; see `crate::agent::auth_method::session_token_auth_gate`
        // P42: `cfg.base_url` is checked with the one session-delivery predicate for every BYOK status
        let auth_method = self.auth_method_id.load();
        let gate =
            SessionTokenAuthGate::new(auth_method.as_deref(), model_facts.byok, &cfg.base_url);
        let use_bearer_resolver = gate.active();
        self.log_auth_gate_unknown("reconstruct_full_config", gate, &cfg.base_url);
        // Refresh the session token before the sampler reads it; gated to sessions that use it.
        if use_bearer_resolver && let Some(am) = self.auth_manager.as_ref() {
            let _ = am.auth().await;
        }
        // Session path: only seed a wire-valid AT
        // Hard-expired keys must not land in default headers when the resolver has nothing to stamp
        let api_key = if use_bearer_resolver {
            // `use_bearer_resolver` means the destination may receive the session token.
            // A session from another authority must not seed the default headers either.
            self.auth_manager
                .as_ref()
                .filter(|_| ActiveAuthBackend::default().is_fuigo_authority())
                .and_then(|am| am.current_wire_valid().map(|a| a.key))
        } else {
            // P42: the buffered key was resolved for whatever destination was current then.
            // Re-check it against THIS request's destination: a session token buffered by an earlier turn
            // (or substituted by the kill switch, or kept across a model override while the config was
            // unparseable) must not ride along to a destination that may not receive it, expired or not.
            crate::auth::session_delivery::withhold_session_bearer(
                creds.api_key,
                &cfg.base_url,
                self.auth_manager.as_deref(),
                "reconstruct_full_config",
            )
        };
        let auth_scheme = model_facts.auth_scheme;
        let mut extra_headers = cfg.extra_headers;
        crate::agent::config::inject_url_derived_headers(
            &mut extra_headers,
            creds.alpha_test_key.as_deref(),
            &cfg.base_url,
        );
        let compaction_at_tokens = target.map_or_else(
            || self.compaction_at_tokens.get(),
            |cfg| cfg.compaction_at_tokens,
        );
        let compactions_remaining = target.map_or_else(
            || self.compactions_remaining.get(),
            |cfg| cfg.compactions_remaining,
        );
        let supports_backend_search = target.map_or_else(
            || self.supports_backend_search.get(),
            |cfg| cfg.supports_backend_search,
        );
        let programmatic_tool_calling = target.map_or_else(
            || self.programmatic_tool_calling.get(),
            |cfg| cfg.programmatic_tool_calling,
        );
        if compactions_remaining.is_some() || compaction_at_tokens.is_some() {
            let has_compaction_summary = self
                .chat_state_handle
                .get_last_compaction_prompt_index()
                .await
                .is_some();
            if let Some(value) =
                compactions_remaining.and_then(|c| c.resolve(has_compaction_summary))
            {
                extra_headers.insert("x-compactions-remaining".to_string(), value.to_string());
            }
            // Send on the uncompacted prefix; drop the header once the session compacts.
            if !has_compaction_summary
                && let Some(value) = compaction_at_tokens
                    .and_then(|c| c.resolve(cfg.context_window.get(), threshold))
            {
                extra_headers.insert("x-compaction-at".to_string(), value.to_string());
            }
        }
        let extra_response_includes = crate::agent::config::response_include_extensions(
            supports_backend_search,
            &cfg.api_backend,
            &cfg.base_url,
        );
        let mut sampler = SamplingConfig {
            subscription: None,
            subscription_resolver: None,
            api_key,
            base_url: cfg.base_url,
            flux_base_url: Some(self.models_manager.endpoints().fuigo_api_base_url.clone()),
            model: cfg.model,
            max_completion_tokens: cfg.max_completion_tokens,
            temperature: cfg.temperature,
            top_p: cfg.top_p,
            api_backend: cfg.api_backend,
            auth_scheme,
            extra_headers,
            extra_response_includes,
            query_params: cfg.query_params.clone(),
            env_http_headers: cfg.env_http_headers.clone(),
            context_window: cfg.context_window.get(),
            max_request_bytes: cfg.max_request_bytes,
            client_version: creds.client_version,
            reasoning_effort: cfg.reasoning_effort,
            force_http1: false,
            max_retries: cfg.max_retries.or(Some(self.max_retries)),
            stream_tool_calls: cfg.stream_tool_calls.unwrap_or(false),
            idle_timeout_secs: None,
            client_identifier: self.client_identifier.clone(),
            deployment_id: crate::managed_config::resolve_deployment_id(
                crate::managed_config::resolve_deployment_key().as_deref(),
            ),
            user_id: self
                .auth_manager
                .as_ref()
                .and_then(|am| am.current_or_expired())
                .filter(|a| a.is_fuigo_auth())
                .map(|a| a.user_id),
            origin_client: self.origin_client.clone(),
            // Attribute sampler 401s against the bearer sent on the wire.
            // `None` for sessions spawned without an `AuthManager` (BYOK direct, certain test fixtures)
            attribution_callback: self.attribution_callback.clone(),
            // Per-request bearer override is only valid for session-token auth.
            // Explicit API-key/env-key models must keep their configured bearer and must not be overwritten by the interactive session token
            bearer_resolver: if use_bearer_resolver {
                self.auth_manager.as_ref().map(|am| {
                    crate::auth::credential_provider::WireValidBearerResolver::shared(am.clone())
                })
            } else {
                None
            },
            supports_backend_search,
            programmatic_tool_calling,
            compactions_remaining,
            compaction_at_tokens,
            // The sampler sends the opt-in header itself when this is set.
            doom_loop_recovery: self.doom_loop_recovery,
            header_injector: Some(std::sync::Arc::new(TraceContextInjector)),
            dispatch_gate: Some(std::sync::Arc::new(
                ParkGate::new(
                    self.session_info.id.0.to_string(),
                    role,
                    self.rebuild_spec
                        .session_writer
                        .clone()
                        .map(|writer| (self.held_wakes.clone(), writer)),
                )
                .for_subagent(self.startup_hints.is_subagent)
                .for_pick(switch_target.is_some())
                .with_launch_token(self.auth_manager.as_ref(), model_facts.byok),
            )),
            stated_wait_cap: self
                .refusal_prompt
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .wait_capped
                .then_some(fuigo_sampling_types::refusal::STATED_WAIT_CAP),
            mtls_cert_dir: cfg.mtls_cert_dir,
            prompt_cache_ttl: cfg.prompt_cache_ttl,
            rate_limit_retry_threshold: cfg.rate_limit_retry_threshold,
            reasoning_summary: cfg.reasoning_summary,
        };
        if let Some(target) = target {
            inherit(&mut sampler, target);
        } else if let Some(provider) = selected_provider {
            crate::auth::subscription::inference::configure(&mut sampler, &provider, false);
        }
        sampler
    }

    /// Install the auto-mode permission classifier with a live LLM side-query.
    /// It follows the laziness-classifier pattern: `prepare_chat_completion` and `conversation_collect` run on a LocalSet task.
    /// A channel bridges the `Send` permission actor.
    /// The heuristic runs only when the side-query errors or returns unparseable text.
    pub(crate) async fn wire_permission_auto_llm_classifier(self: &Arc<Self>) {
        // `is_auto_mode()` is only true when the gated `set_auto_mode` call sites (spawn and SetAutoMode) flipped the permission manager to auto
        // This guard already prevents wiring whenever the feature gate is off
        if !self.permissions.is_auto_mode() {
            return;
        }
        // Idempotency: if a side-query worker is already wired, don't spawn another.
        // Reconnect (load_session) and repeated SetAutoMode { enabled: true } can call this again
        // Re-wiring would leak the prior spawn_local worker blocked on a dropped receiver while a new task handles requests
        if self.permissions.has_llm_side_query() {
            return;
        }
        // Resolve the `[auto_mode]` config (local config, then remote, then the built-in default)
        // When auto mode is enabled and unconfigured, the classifier uses the current model at low reasoning effort (if the model supports it)
        // It uses the `just_command` prompt; local config and remote settings override these
        let (auto_cfg, explicit_classifier) =
            crate::util::config::resolve_auto_mode_config_from_disk_with_provenance();
        let session_model = self
            .chat_state_handle
            .get_sampling_config()
            .await
            .map(|c| c.model)
            .unwrap_or_default();
        // Route the classifier to a dedicated model when a slug is configured
        // A None or unresolvable slug falls back to the session client and model
        let classifier_choice = auto_cfg.classifier_model.as_deref().map(|slug| {
            crate::agent::config::HelperModelChoice::of(explicit_classifier.as_deref(), slug)
        });
        let aux_classifier_sampler = match (auto_cfg.classifier_model.as_deref(), classifier_choice)
        {
            (Some(slug), Some(choice)) => self.resolve_auto_classifier_sampler(slug, choice).await,
            _ => None,
        };
        // P90 F6: an explicit classifier that cannot be used must not be replaced by the
        // session's subscription model (checked per request: the session model can change).
        let classifier_route = auto_cfg.classifier_model.clone().zip(classifier_choice);
        let explicit_classifier_unusable = aux_classifier_sampler
            .is_none()
            .then(|| classifier_route.clone())
            .flatten()
            .filter(|(_, choice)| *choice == crate::agent::config::HelperModelChoice::Explicit);
        // Built-in defaults: the just_command prompt, and low effort if the model ACTUALLY used supports it
        // That model is the resolved aux model, else the session model we fall back to when the slug is unset/unresolvable
        // Explicit config overrides
        let models = self.models_manager.models();
        let effective_supports_re = crate::agent::config::effective_classifier_supports_re(
            aux_classifier_sampler
                .as_ref()
                .map(|(_, model, _)| model.as_str()),
            &session_model,
            &models,
        );
        let (prompt_type, classifier_reasoning_effort) =
            crate::util::config::auto_mode_classifier_defaults(&auto_cfg, effective_supports_re);
        let classify_timeout = crate::util::config::auto_mode_classify_timeout(&auto_cfg);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
            Vec<fuigo_workspace::permission::ClassifierMessage>,
            tokio::sync::oneshot::Sender<
                Result<String, fuigo_workspace::permission::ClassifierFailure>,
            >,
        )>();
        let session = Arc::clone(self);
        // P121 (K6): the helper resolved above is kept only for as long as the model and the catalog
        // it was resolved against stay as they are; a model switch or a catalog reload rebuilds it.
        let mut helper_cache = crate::agent::helper_epoch::EpochCache::new();
        let seeded_epoch = session.models_manager.helper_epoch();
        let seeded = ClassifierHelper {
            aux: aux_classifier_sampler,
            unusable: explicit_classifier_unusable,
            effort: classifier_reasoning_effort,
        };
        helper_cache
            .get_or_rebuild(seeded_epoch, || async { seeded })
            .await;
        let rebuild_cfg = auto_cfg.clone();
        // One shared worker serializes parent and subagent classifier requests.
        tokio::task::spawn_local(async move {
            while let Some((messages, mut respond_to)) = rx.recv().await {
                if respond_to.is_closed() {
                    continue;
                }
                let request_span = region!("permission.classifier_request", Parent::Root);
                let classify = async {
                    let epoch = session.models_manager.helper_epoch();
                    let helper = helper_cache
                        .get_or_rebuild(epoch, || {
                            session.build_classifier_helper(&classifier_route, &rebuild_cfg)
                        })
                        .await;
                    let aux_classifier_sampler = &helper.aux;
                    let explicit_classifier_unusable = &helper.unusable;
                    let classifier_reasoning_effort = helper.effort;
                    // P90 F6: the session's model can change after this worker was wired, so
                    // the cached classifier route is re-judged against it per request.
                    let cached = match (&aux_classifier_sampler, &classifier_route) {
                        (Some(aux), Some((slug, choice))) => {
                            let current = session.reconstruct_full_config(CallRole::Side).await;
                            match crate::agent::config::cached_helper_route(
                                *choice,
                                session.models_manager.model_in_catalog(slug),
                                &current,
                            ) {
                                crate::agent::config::CachedHelperRoute::Keep => Some(aux),
                                crate::agent::config::CachedHelperRoute::UseSession => None,
                                crate::agent::config::CachedHelperRoute::Refuse => {
                                    return Err(
                                        fuigo_workspace::permission::ClassifierFailure::TransportError(
                                            format!(
                                                "the configured auto-mode classifier model \
                                                 {slug:?} cannot be used; Fuigo will not classify \
                                                 with the subscription model instead"
                                            ),
                                        ),
                                    );
                                }
                            }
                        }
                        (aux, _) => aux.as_ref(),
                    };
                    let (sampling_client, model, context_window) = match cached {
                        Some((client, model, context_window)) => {
                            (client.clone(), model.clone(), *context_window)
                        }
                        None => {
                            session.refresh_token_if_expired().await;
                            let config = session.reconstruct_full_config(CallRole::Side).await;
                            if let Some((slug, choice)) = explicit_classifier_unusable
                                && crate::agent::config::explicit_helper_fallback_refused(
                                    None, &config, *choice,
                                )
                            {
                                return Err(
                                    fuigo_workspace::permission::ClassifierFailure::TransportError(
                                        format!(
                                            "the configured auto-mode classifier model {slug:?} \
                                             cannot be used; Fuigo will not classify with the \
                                             subscription model instead"
                                        ),
                                    ),
                                );
                            }
                            let context_window = config.context_window;
                            let model = config.model.clone();
                            let client =
                                fuigo_sampler::SamplingClient::new(config).map_err(|e| {
                                    fuigo_workspace::permission::ClassifierFailure::TransportError(
                                        e.to_string(),
                                    )
                                })?;
                            (client, model, context_window)
                        }
                    };
                    let session_id = session.session_info.id.to_string();
                    let items = messages
                        .into_iter()
                        .map(|m| match m.role {
                            fuigo_workspace::permission::ClassifierMessageRole::System => {
                                ConversationItem::system(m.text)
                            }
                            fuigo_workspace::permission::ClassifierMessageRole::User => {
                                ConversationItem::user(m.text)
                            }
                        })
                        .collect::<Vec<_>>();
                    let input_tokens = fuigo_chat_state::estimate_conversation_tokens(&items);
                    if !classifier_request_fits_context(input_tokens, context_window) {
                        return Err(
                            fuigo_workspace::permission::ClassifierFailure::TransportError(
                                "permission auto classifier request exceeds context window"
                                    .to_owned(),
                            ),
                        );
                    }
                    let request = ConversationRequest {
                        items,
                        tools: vec![],
                        hosted_tools: vec![],
                        tool_choice: None,
                        model: Some(model),
                        // Thinking modes can reject explicit temperature or output limits, so retain provider defaults; the schema bounds output
                        temperature: None,
                        max_output_tokens: None,
                        // Structured output: constrain the model to the {thinking, shouldBlock, reason} schema
                        // The response is then guaranteed parseable (parity with forced-classify tooling)
                        json_schema: Some(
                            fuigo_workspace::permission::classifier_output_json_schema(),
                        ),
                        // Resolved `[auto_mode]` effort: explicit config/remote, else the built-in `Low` default when the model supports it
                        // None means the provider default
                        reasoning_effort: classifier_reasoning_effort,
                        x_fuigo_conv_id: Some(format!("perm-classifier-{}", uuid::Uuid::new_v4())),
                        x_fuigo_req_id: Some(format!("fuigo-perm-auto-{}", uuid::Uuid::new_v4())),
                        x_fuigo_session_id: Some(session_id),
                        x_fuigo_agent_id: Some(fuigo_telemetry::id::agent_id()),
                        ..ConversationRequest::default()
                    };
                    let fut = sampling_client.conversation_collect(request);
                    let response = tokio::time::timeout(classify_timeout, fut)
                        .await
                        .map_err(|_| fuigo_workspace::permission::ClassifierFailure::Timeout)?
                        .map_err(|e| {
                            fuigo_workspace::permission::ClassifierFailure::TransportError(
                                e.to_string(),
                            )
                        })?;
                    Ok(response.assistant_text())
                };
                let result = tokio::select! {
                    biased;
                    _ = respond_to.closed() => {
                        request_span.close();
                        continue;
                    }
                    result = classify => result,
                };
                if let Err(error) = &result {
                    tracing::warn!(%error, "permission auto classifier side-query failed");
                }
                request_span.close();
                let _ = respond_to.send(result);
            }
        });
        let clf =
            fuigo_workspace::permission::LlmPermissionClassifier::with_channel(tx, prompt_type);
        debug_assert!(
            clf.has_side_query(),
            "channel-wired classifier must report has_side_query"
        );
        self.permissions.set_classifier_with_side_query(clf, true);
        tracing::info!(
            session_id = %self.session_info.id,
            "Wired live LLM permission auto-mode classifier (session sampling channel)"
        );
    }

    /// Resolve a standalone aux-model `SamplerConfig` for `slug` via the shared catalog routing, gathering the session-local auth context once.
    /// The routing is Tier-1 catalog creds / Tier-2 Ferrox Labs-proxy via session token / `FUIGO_API_KEY` / deployment key.
    /// Shared by image-describe and the classifier so the gather can't drift.
    /// `None` means the caller falls back to the session model.
    pub(super) async fn resolve_aux_sampler_config(
        &self,
        slug: &str,
        choice: crate::agent::config::HelperModelChoice,
    ) -> Option<fuigo_sampler::SamplerConfig> {
        let creds = self.chat_state_handle.get_credentials().await;
        let held = self
            .auth_manager
            .as_ref()
            .and_then(|am| am.current_or_expired());
        let models = self.models_manager.models();
        let endpoints = self.models_manager.endpoints();
        let disable_api_key_auth = self
            .auth_manager
            .as_ref()
            .map(|am| am.fuigo_com_config().api_key_auth_disabled())
            .unwrap_or(false);
        self.models_manager.with_allowlist(|allowlist| {
            crate::agent::config::resolve_aux_model_sampling_config_for_held(
                slug,
                &models,
                &endpoints,
                held.as_ref(),
                disable_api_key_auth,
                creds.alpha_test_key.clone(),
                creds.client_version.clone(),
                choice,
                allowlist,
            )
        })
    }

    /// Resolve a dedicated sampler for the Auto-mode classifier model `slug`, stamping session-local auth/attribution like image-describe.
    /// Image-describe relies on the resolver, not a config override, for `base_url`/`api_backend` so credentials stay consistent.
    /// `None` means the caller falls back to the session client and model.
    /// P121 (K6). Resolve the classifier's helper route against the model and catalog as they are now.
    async fn build_classifier_helper(
        &self,
        route: &Option<(String, crate::agent::config::HelperModelChoice)>,
        auto_cfg: &crate::agent::config::AutoModeConfig,
    ) -> ClassifierHelper {
        let aux = match route {
            Some((slug, choice)) => self.resolve_auto_classifier_sampler(slug, *choice).await,
            None => None,
        };
        let unusable = aux
            .is_none()
            .then(|| route.clone())
            .flatten()
            .filter(|(_, choice)| *choice == crate::agent::config::HelperModelChoice::Explicit);
        let session_model = self
            .chat_state_handle
            .get_sampling_config()
            .await
            .map(|c| c.model)
            .unwrap_or_default();
        let models = self.models_manager.models();
        let supports_re = crate::agent::config::effective_classifier_supports_re(
            aux.as_ref().map(|(_, model, _)| model.as_str()),
            &session_model,
            &models,
        );
        let (_prompt_type, effort) =
            crate::util::config::auto_mode_classifier_defaults(auto_cfg, supports_re);
        ClassifierHelper {
            aux,
            unusable,
            effort,
        }
    }

    pub(super) async fn resolve_auto_classifier_sampler(
        &self,
        slug: &str,
        choice: crate::agent::config::HelperModelChoice,
    ) -> Option<(fuigo_sampler::SamplingClient, String, u64)> {
        let active_session_config = self.reconstruct_full_config(CallRole::Side).await;
        let mut cfg = crate::agent::config::explicit_helper_route(
            self.resolve_aux_sampler_config(slug, choice).await,
            self.models_manager.model_in_catalog(slug),
            &active_session_config,
            choice,
        )?;
        crate::agent::config::stamp_session_local_sampler_fields(
            &mut cfg,
            &active_session_config,
            self.client_identifier.clone(),
            Some(self.max_retries),
            choice,
        );
        let model = cfg.model.clone();
        let context_window = cfg.context_window;
        let client = fuigo_sampler::SamplingClient::new(cfg)
            .map_err(
                |e| tracing::warn!(error = %e, "auto classifier aux sampler build failed; using session model"),
            )
            .ok()?;
        Some((client, model, context_window))
    }

    #[tracing::instrument(
        name = "session.prepare_chat_completion",
        skip_all,
        fields(force_http1)
    )]
    pub(super) async fn prepare_chat_completion(
        &self,
        force_http1: bool,
        role: CallRole,
    ) -> Result<fuigo_sampler::SamplingClient, acp::Error> {
        // Not a wait as below: the work (memory, recap) would hold its lock for as long as the model is missing.
        if crate::session::quiesce::awaits_own_model(self.session_info.id.0.as_ref()) {
            return Err(crate::acp_error::session_unavailable(
                "the session's own model is not available yet",
            ));
        }
        // P189: every side call (turn summary, title refresh, recap, compaction, memory, goal, laziness) waits while its session tree is parked
        crate::session::quiesce::wait_model_allowed(self.session_info.id.0.as_ref()).await;
        // Check if the JWT token is expired/near-expiration and refresh from config if needed
        self.refresh_token_if_expired().await;

        let mut full_config = self.reconstruct_full_config(role).await;
        full_config.force_http1 = force_http1;
        let sampling_client =
            fuigo_sampler::SamplingClient::new(full_config).map_err(|e| self.to_acp_error(e))?;

        Ok(sampling_client)
    }

    // --------------------------------------------------------------
    // Sampler-driven turn: per-turn config refresh and failure recovery
    // --------------------------------------------------------------

    // (See `SamplerFailureRecovery` enum near the bottom of the impl block.)

    /// Refresh auth and push a fresh `SamplerConfig` before each turn.
    pub(crate) async fn prepare_sampler_for_turn(&self) {
        if self.refusal_prompt.lock().unwrap().state
            == fuigo_sampling_types::refusal::PromptState::Terminal
        {
            return;
        }
        if self.refusal_prompt.lock().unwrap().refreshes == 0 {
            self.refresh_token_if_expired().await;
        }
        let credentials = self.chat_state_handle.credentials_revision();
        let login = self.summary_login();
        let mut sampler_config = self
            .reconstruct_full_config(crate::session::acp_session::CallRole::Main)
            .await;
        self.refusal_prompt.lock().unwrap().refreshable = self
            .auth_gate(&sampler_config.model, &sampler_config.base_url)
            .active();
        if self.tool_context.task_output_token_budget.is_some()
            || self.tool_context.sampler_retry_only_before_output
        {
            sampler_config.doom_loop_recovery = None;
        }
        // Carry over the session's per-chunk idle timeout via `SamplerConfig.idle_timeout_secs`
        sampler_config.idle_timeout_secs = Some(self.inference_idle_timeout.as_secs());
        self.turn_summary_origin
            .replace(Some((sampler_config.model.clone(), credentials, login)));
        self.sampler_handle.update_config(sampler_config);
    }

    /// P42: whether `error` is a 401 on a request the session token was withheld from because its destination
    /// may not receive it (`session_delivery::session_may_reach`). A request that carried a credential
    /// (`SentCredential::Sent`: a BYOK key, `FUIGO_API_KEY`, a static key) is a real rejection, not this.
    pub(super) fn session_withheld_401(
        &self,
        error: &fuigo_sampler::SamplingErrorInfo,
        model_id: &str,
        base_url: &str,
    ) -> bool {
        let is_401 = matches!(error.kind, fuigo_sampler::SamplingErrorKind::Auth)
            || error.status_code == Some(401);
        if !is_401
            || error.credential == fuigo_sampling_types::SentCredential::Sent
            || crate::auth::session_delivery::session_may_reach(base_url)
        {
            return false;
        }
        // The same endpoint-aware provider resolution `reconstruct_full_config` uses: a native subscription (or
        // any auth provider) attaches its own credential at dispatch, after the sampler recorded `Missing`, so its
        // 401 is a real rejection, not a withheld session.
        if crate::auth::subscription::inference::selected_for_endpoint(model_id, base_url).is_some()
        {
            return false;
        }
        let (facts, provider) = self.model_auth_state(model_id);
        if provider.is_some() || facts.byok == crate::agent::auth_method::ModelByok::Byok {
            return false;
        }
        self.auth_gate(model_id, base_url).is_session_based
    }

    /// Fold an auth remedy into a turn failure: its advice becomes the tail of the message.
    /// Its `turn_error_type` becomes the classification the client keys its re-auth prompt off.
    fn apply_auth_remedy(
        &self,
        remedy: &crate::auth::AuthRemedy,
        message: String,
        status_code: Option<u16>,
    ) -> (&'static str, String) {
        fuigo_telemetry::unified_log::info(
            "auth: turn failure classified",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "status_code": status_code,
                "remedy": format!("{remedy:?}"),
            })),
        );
        let message = match remedy.advice() {
            Some(advice) => format!("{message}\n\n{advice}"),
            None => message,
        };
        (remedy.turn_error_type(), message)
    }

    /// Terminal failure for a turn the auth-retry budget gave up on, the one terminal path that lives outside [`Self::handle_sampling_failure`].
    ///
    /// Every terminal path owes the client one `RetryState::Failed`: it is what raises the pager's re-auth prompt and its turn-failed block.
    /// This arm used to return its `acp::Error` without one, so a turn that died on repeated 401s ended in silence.
    /// Terminal failure when consecutive Length salvages exceed the cap.
    /// Executing more calls is not converging, so report the pre-salvage `MaxTokensTruncation` failure.
    /// The sampler emitted only Completed events for these samples, so the error signal is recorded here.
    pub(crate) async fn fail_turn_length_salvage_exhausted(&self) -> acp::Error {
        let kind = fuigo_sampler::SamplingErrorKind::MaxTokensTruncation;
        let message = fuigo_sampling_types::SamplingError::MaxTokensTruncation.to_string();
        self.signals_handle().record_error_typed(kind.as_str());
        self.log_terminal_failure(kind.as_str(), None, &message);
        self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Failed {
                error_type: kind.as_str().to_owned(),
                message: message.clone(),
                upstream: Default::default(),
                verdicts: None,
            },
        ))
        .await;
        let mut error = acp::Error::internal_error().data(
            crate::sampling::error::terminal_error_data(message, None, kind),
        );
        if let Some(data) = error.data.as_mut() {
            data[super::tool_calls::NOT_RUN_KEY] = super::tool_calls::ANSWER_CUT.into();
        }
        error
    }

    pub(crate) async fn fail_turn_auth_budget_exhausted(&self, message: String) -> acp::Error {
        const STATUS: Option<u16> = Some(401);
        let (error_type, message) = match self.auth_manager.as_ref() {
            Some(auth_manager) => self.apply_auth_remedy(
                &auth_manager.auth_remedy().after_retries_exhausted(),
                message,
                STATUS,
            ),
            None => ("auth", message),
        };
        self.log_terminal_failure(error_type, STATUS, &message);
        self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Failed {
                error_type: error_type.to_owned(),
                message: message.clone(),
                upstream: fuigo_sampling_types::error::UpstreamError {
                    http_status: STATUS,
                    ..Default::default()
                },
                verdicts: None,
            },
        ))
        .await;
        acp::Error::internal_error().data(crate::sampling::error::terminal_error_data(
            message,
            STATUS,
            fuigo_sampler::SamplingErrorKind::Auth,
        ))
    }

    fn log_terminal_failure(&self, error_type: &str, status_code: Option<u16>, message: &str) {
        let auth = self
            .auth_manager
            .as_ref()
            .and_then(|am| am.current_or_expired());
        let reauthable = is_reauthable_failure(Some(error_type), message);
        fuigo_telemetry::unified_log::warn(
            "turn.terminal_failure",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "error_type": error_type,
                "status_code": status_code,
                "reauthable": reauthable,
                "auth_mode": auth.as_ref().map(|a| format!("{:?}", a.auth_mode)),
                "key_prefix": auth.as_ref().map(|a| fuigo_auth::bearer_fingerprint(&a.key)),
                "expires_at": auth
                    .as_ref()
                    .and_then(|a| a.expires_at.map(|e| e.to_rfc3339())),
                "message": fuigo_telemetry::sent_credentials::truncate_chars(message, 300).0,
            })),
        );
    }

    /// The failed request's usage never arrived: fail the task budget closed (budgeted children) or mark the session totals incomplete.
    /// Send-only, not spawned: the mark must be in the actor's mailbox before the completing turn's billing epilogue reads the ledger.
    /// It must also land before a queued prompt promotes and resets the ledger.
    fn mark_turn_usage_unaccounted(self: &Arc<Self>) {
        if self.tool_context.task_output_token_budget.is_some() {
            self.tool_context.fail_task_output_usage_closed();
        } else {
            self.chat_state_handle
                .mark_usage_incomplete_nowait(true, true);
        }
    }

    /// Park eligibility for a credential-less 401: kill switch on, provably no credential on the
    /// wire, a self-healing remedy (manual/provider login stays terminal). One predicate so the two
    /// fail-closed gates cannot drift.
    fn uncharged_401_park_eligible(
        &self,
        am: &crate::auth::AuthManager,
        credential: fuigo_sampling_types::SentCredential,
    ) -> bool {
        self.uncharged_401_park_enabled
            && credential.is_missing()
            && am.auth_remedy().is_self_healing()
    }

    /// Park outcome plus its log line; `dispatch_skipped` marks the already-parked arm.
    fn park_uncharged_401(
        &self,
        credential: fuigo_sampling_types::SentCredential,
        dispatch_skipped: bool,
    ) -> SamplerFailureRecovery {
        tracing::warn!(
            session_id = %self.session_info.id.0,
            dispatch_skipped,
            "auth recovery: credential-less 401, parking on uncharged resubmit"
        );
        fuigo_telemetry::unified_log::warn(
            "auth recovery: credential-less 401, parking on uncharged resubmit",
            Some(self.session_info.id.0.as_ref()),
            dispatch_skipped.then(|| serde_json::json!({ "dispatch": "skipped_already_parked" })),
        );
        SamplerFailureRecovery::RefreshAuthAndResubmit {
            credential,
            store: RecoveredStore::SessionToken,
        }
    }

    /// The budget denial that refused the turn's current model request, if a budget refused it: the
    /// one its admission recorded, else a refusal by the sampler's process limits named by `message`.
    async fn turn_request_budget_denial(
        &self,
        message: &str,
    ) -> Option<crate::acp_error::ExecutionBudgetDenial> {
        let execution =
            crate::session::execution_state::Execution::current(&self.session_info.id.to_string());
        if let Some(denial) = execution
            .as_ref()
            .and_then(|execution| execution.take_turn_request_denial())
        {
            return Some(denial);
        }
        let rule = crate::session::execution_state::process_limit_rule(message)?;
        let state = match execution {
            Some(execution) => execution.snapshot().await.ok(),
            None => None,
        };
        Some(state.map_or_else(
            || crate::acp_error::ExecutionBudgetDenial::without_token_figures(rule),
            |state| crate::session::execution_state::budget_denial(&state, rule),
        ))
    }

    async fn notify_sampling_stop(
        &self,
        state: crate::extensions::notification::RetryState,
        limit: Option<&crate::sampling::LimitHit>,
    ) {
        let meta = limit.map(|hit| {
            let mut meta = serde_json::Map::new();
            meta.insert("limit".into(), serde_json::json!(hit));
            if let Some(model) = self
                .models_manager
                .failover_model(&hit.model_id, &hit.provider_id)
            {
                meta.insert("failoverModel".into(), model.into());
            }
            meta
        });
        self.send_fuigo_notification_with_extra_meta(
            FuigoSessionUpdate::RetryState(state),
            meta,
            crate::session::storage::jsonl::AppendDurability::Buffered,
        )
        .await;
    }

    /// Classify a terminal sampler failure and decide recovery.
    /// `attempts_made` includes the sampler's resends and all earlier submissions of this call.
    /// `transient`: turn-loop retry state (the loop owns the counters).
    /// `park`: already parked — a still-credential-less 401 re-parks without a recovery dispatch.
    pub(crate) async fn handle_sampling_failure(
        self: &Arc<Self>,
        error: fuigo_sampler::SamplingErrorInfo,
        attempts_made: u32,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
    ) -> Result<SamplerFailureRecovery, acp::Error> {
        use fuigo_sampler::SamplingErrorKind;

        // Contract D.4: a request the execution's token-budget guard refused is a DENIAL, reported
        // through the same contract as a headless permission denial, not a provider failure. The
        // sampler flattens every admission refusal to a status-less `InvalidConfiguration` (kind
        // `api`), so the refusal itself is read from the failed request's own admission
        // (`Execution::begin_turn_request`), which recorded it while it was still typed: a side
        // call's refusal or an earlier request's can never be read here. Checked first: nothing
        // below may retry, compact, or relabel a refusal, and nothing was dispatched, so there is
        // no usage to account.
        //
        // P44: the same holds for the model-call and runtime limits. The durable execution's refusals
        // are recorded like the token guard's; a refusal by the sampler's own process-wide counter or
        // clock is read off this request's error (`process_limit_rule`), with the execution's token
        // counters as its figures.
        if error.kind == SamplingErrorKind::Api
            && error.status_code.is_none()
            && let Some(denial) = self.turn_request_budget_denial(&error.message).await
        {
            let err = denial.to_acp_error();
            self.log_terminal_failure(
                crate::acp_error::EXECUTION_BUDGET_DENIED_CODE,
                None,
                &denial.message(),
            );
            return Err(err);
        }

        // A2.1: STOP and PAUSE terminate before compaction, 4c, and 4d. The sole
        // exception is one bare-401 session-token refresh in this user prompt.
        let upstream = error.upstream();
        let classification = upstream.classification();
        let (failed_model_id, failed_base_url) = self
            .chat_state_handle
            .get_sampling_config()
            .await
            .map(|c| (c.model, c.base_url))
            .unwrap_or_default();
        let chatgpt_refusal =
            classification.reason == fuigo_sampling_types::refusal::CHATGPT_SIGN_IN;
        if !chatgpt_refusal
            && let Some(launch) = crate::auth::launch_credential()
            && (matches!(error.kind, SamplingErrorKind::Auth) || upstream.http_status == Some(401))
            && self.model_auth_state(&failed_model_id).0.byok
                != crate::agent::auth_method::ModelByok::Byok
            && crate::auth::subscription::inference::selected_for_endpoint(
                &failed_model_id,
                &failed_base_url,
            )
            .is_none()
        {
            if launch.api_key.is_none()
                && let Some(manager) = &self.auth_manager
                && let Err(error) = manager.check_launch_token()
            {
                return Err(crate::acp_error::internal_error(error.to_string()));
            }
            if upstream.http_status == Some(401) {
                // Flux names a revoked or malformed home key itself; keep its words.
                let message = if classification.reason == "homeKey" {
                    error.message.as_str()
                } else if launch.api_key.is_some() {
                    "Request failed. Restart with a valid key."
                } else {
                    "Request failed. Restart with a new token."
                };
                return Err(crate::acp_error::internal_error(message));
            }
        }
        let limit = fuigo_sampler::retry::limit_hit(
            &error,
            &self
                .models_manager
                .limit_provider(&failed_model_id, &failed_base_url),
            &failed_model_id,
        );
        let with_limit = |error: acp::Error| {
            *self.tool_context.turn_limit.lock() = limit.clone();
            error
        };
        let session_withheld =
            self.session_withheld_401(&error, &failed_model_id, &failed_base_url);
        let provider_veto = provider_vetoed(&error);
        if provider_veto {
            transient.output_retries.stop();
        }
        let refreshable = !provider_veto
            && classification.refresh_eligible(error.upstream().http_status.unwrap_or(0), true)
            && self.auth_gate(&failed_model_id, &failed_base_url).active();
        let (terminal, wake_exempt) = {
            let mut prompt = self.refusal_prompt.lock().unwrap();
            prompt.refreshable = refreshable;
            prompt.respond(
                "main",
                error.upstream().http_status.unwrap_or(0),
                Some(&classification),
            );
            // The resubmit has spent the sole exception, even if its answer is transient.
            if prompt.refreshes > 0 {
                prompt.state = fuigo_sampling_types::refusal::PromptState::Terminal;
            }
            (
                prompt.state == fuigo_sampling_types::refusal::PromptState::Terminal,
                prompt.wake_exempt,
            )
        };

        if terminal {
            transient.output_retries.stop();
            if !wake_exempt {
                self.persist_terminal_prompt();
            }
        }

        // On an in-flight salvage continuation, a max-tokens failure or a probable context overflow is not terminal
        // For an overflow, compact-and-resubmit would delete the continue reminder and split the report
        // The turn loop completes the turn truncated with the committed segments
        // Return the typed error quietly: no failure UX, no terminal telemetry
        // Return before the budgeted-child rewrites so the marker survives for workflow children
        // The request's usage never arrived; account for it fail-closed
        //
        // Overflow is the server's own context-length message, or the estimate-over-window signal
        // The estimate is checked without the compaction suppression gate: suppression must not turn an overflowed continuation into a hard failure
        // The estimate heuristic never fires for kinds naming a non-overflow cause
        // Auth failures refresh-and-resubmit below (the resubmit IS the continuation; budgeted children instead fail their grant closed)
        // Rate limits keep their terminal notification, and the deterministic encrypted-content 400 keeps its friendly arm
        let encrypted_content_mismatch = matches!(error.kind, SamplingErrorKind::Api)
            && error.status_code == Some(400)
            && error.message.contains("encrypted_content");
        let quiet_mid_salvage = !terminal
            && mid_salvage_continuation
            && (error.kind == SamplingErrorKind::MaxTokensTruncation
                || fuigo_sampling_types::is_context_length_error(&error.message)
                || (!matches!(
                    error.kind,
                    SamplingErrorKind::Auth | SamplingErrorKind::RateLimited
                ) && !encrypted_content_mismatch
                    && self.estimate_exceeds_error_context_window(&error).await));
        if quiet_mid_salvage {
            self.mark_turn_usage_unaccounted();
            let mut data = crate::sampling::error::terminal_error_data(
                error.message,
                error.status_code,
                SamplingErrorKind::MaxTokensTruncation,
            );
            // Two populations for rollout sizing: either the continuation was unsalvageable at the cap, or the request no longer fit
            // Unsalvageable means empty or a truncated tool-call tail; the sampler folds both into `MaxTokensTruncation`
            // `terminal_error_data` returns the object shape for `MaxTokensTruncation`
            // Guard rather than index-assign so a shape change cannot panic here
            if let Some(obj) = data.as_object_mut() {
                obj.insert(
                    crate::sampling::error::SALVAGE_CAUSE_KEY.to_owned(),
                    serde_json::json!(if error.kind == SamplingErrorKind::MaxTokensTruncation {
                        crate::sampling::error::SALVAGE_CAUSE_EMPTY
                    } else {
                        crate::sampling::error::SALVAGE_CAUSE_OVERFLOW
                    }),
                );
            }
            return Err(acp::Error::internal_error()
                .data(crate::acp_error::typed_error_data(Some(data), "")));
        }

        if self.tool_context.task_output_token_budget.is_some() {
            self.tool_context.fail_task_output_usage_closed();
            let message = format!(
                "budgeted workflow child model request failed; output grant exhausted: {}",
                error.message
            );
            self.log_terminal_failure("output_budget_usage_unknown", error.status_code, &message);
            // Arms that used to send a bare string gain the typed object but no `http_status`: a status (401) changes what clients do
            return Err(with_limit(prompt_terminal_error(&error, message, None)));
        }
        if self.tool_context.sampler_retry_only_before_output {
            self.mark_turn_usage_unaccounted();
            let message = format!(
                "workflow child model request failed; usage may understate real spend: {}",
                error.message
            );
            self.log_terminal_failure(
                "workflow_child_sampling_failed",
                error.status_code,
                &message,
            );
            return Err(with_limit(prompt_terminal_error(&error, message, None)));
        }

        // Never compact mid-salvage: the rewrite would drop the continue reminder and split the joined report
        // Genuine overflows already completed truncated in the quiet arm above
        // The remaining mid-salvage kinds (rate limit) take their terminal arms below
        let output_retries_left = transient.output_retries.remaining();
        let can_resend = StepSends::can_resend(&transient.output_retries);
        if can_resend
            && StepSends::summary_room() > 0
            && !mid_salvage_continuation
            && let Some(attempt) = self.overflow_compaction_attempt(&error).await
        {
            let counter = &self.compaction.overflow_compactions_since_response;
            counter.set(counter.get() + 1);
            if let Err(e) = self.run_auto_compaction(attempt, false).await {
                if Self::is_auth_compact_error(&e) && !self.is_terminal_prompt_refusal(&e) {
                    return Err(self.surface_compact_auth_failure(e).await);
                }
                return Err(e);
            }
            return Ok(SamplerFailureRecovery::CompactAndResubmit);
        }

        // Telemetry and notification for terminal failures
        // The drainer already recorded `record_error_typed` from the `SamplingEvent::Failed` event
        // Here we send the `RetryState::Failed` notification, which the drainer intentionally skips because it would fire mid-retry
        let detailed_message = error.message.clone();

        // 2. Encrypted-content mismatch: friendly error, no retry.
        //    Detect via the BadRequest and "encrypted_content" message pattern that `SamplingError::is_encrypted_content_error` used in the legacy path
        if !terminal && encrypted_content_mismatch {
            transient.output_retries.stop();
            self.signals_handle()
                .record_error_typed("encrypted_content_mismatch");
            let friendly = "This session's conversation history is incompatible \
                            with the current model. Please start a new session."
                .to_string();
            self.log_terminal_failure("encrypted_content_mismatch", error.status_code, &friendly);
            self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
                crate::extensions::notification::RetryState::Failed {
                    error_type: "encrypted_content_mismatch".to_string(),
                    message: friendly.clone(),
                    upstream: error.upstream(),
                    verdicts: None,
                },
            ))
            .await;
            return Err(acp::Error::invalid_params().data(
                crate::sampling::error::sampling_error_data(friendly, None, &error),
            ));
        }

        if matches!(error.kind, SamplingErrorKind::RateLimited) {
            self.log_terminal_failure("rate_limited", error.status_code, &detailed_message);
            self.notify_sampling_stop(
                crate::extensions::notification::RetryState::Exhausted {
                    attempts: attempts_made,
                    reason: detailed_message.clone(),
                    is_rate_limited: true,
                    error_type: Some(SamplingErrorKind::RateLimited.as_str().to_string()),
                    upstream: error.upstream(),
                    verdicts: None,
                },
                limit.as_ref(),
            )
            .await;
            let acp_err = acp::Error::new(
                crate::sampling::error::RATE_LIMITED_ERROR_CODE,
                "Rate limited".to_string(),
            )
            .data(crate::sampling::error::sampling_error_data(
                detailed_message,
                None,
                &error,
            ));
            return Err(with_limit(acp_err));
        }

        // 4. Auth-401 recovery only applies to refreshable session-token auth (the stable gate, not `creds.auth_type`).
        //    A static api-key isn't refreshable, so retrying re-sends the same rejected bearer and 401-loops the turn
        //    See `crate::agent::auth_method::session_token_auth_gate`.
        // One sampling-config snapshot drives every arm-4 decision, so the provider resolution and the gate can't disagree mid-model-switch
        // Provider-backed models recover via arm 4c below
        // The provider is resolved before the eligibility check so its warnings stay quiet for a 401 that 4c handles
        let auth_provider =
            if matches!(error.kind, SamplingErrorKind::Auth) || error.status_code == Some(401) {
                self.model_auth_provider(&failed_model_id)
            } else {
                None
            };

        let auth_recovery_eligible =
            can_resend && matches!(error.kind, SamplingErrorKind::Auth) && {
                let gate = self.auth_gate(&failed_model_id, &failed_base_url);
                let eligible = gate.active();
                // Log the Unknown-BYOK decision (eligible or not) so a session still 401ing shows whether refresh fired
                self.log_auth_gate_unknown("handle_sampling_failure", gate, &failed_base_url);
                if !eligible && auth_provider.is_none() {
                    tracing::warn!(
                        session_id = %self.session_info.id.0,
                        is_session_based = gate.is_session_based,
                        model_byok = gate.model_byok.as_str(),
                        destination_may_receive_session = gate.destination_may_receive_session,
                        "auth recovery: sampler 401 not refreshable (api-key auth) — surfacing 401",
                    );
                    fuigo_telemetry::unified_log::warn(
                        "auth recovery: sampler 401 not eligible (api-key auth)",
                        Some(self.session_info.id.0.as_ref()),
                        Some(serde_json::json!({
                            "kind": error.kind.as_str(),
                            "status_code": error.status_code,
                            "is_session_based": gate.is_session_based,
                            "model_byok": gate.model_byok.as_str(),
                            "destination_may_receive_session": gate.destination_may_receive_session,
                            "endpoint_is_first_party": gate.destination_may_receive_session,
                        })),
                    );
                }
                eligible
            };

        // A provider-backed model is BYOK, so its gate is inactive and the session arm (4b) can't fire; provider recovery (4c) is exclusive
        // Assert it so a future gate change trips here, not double-recovers.
        debug_assert!(
            !(auth_recovery_eligible && auth_provider.is_some()),
            "a provider-backed model must not be session-recovery-eligible"
        );

        // Observability: a 401 that did NOT classify as `Auth` kind bypasses the session arm 4b; only provider-backed models recover (4c)
        // Make that decision visible; it is otherwise indistinguishable from a failed refresh in the unified log
        if !matches!(error.kind, SamplingErrorKind::Auth)
            && error.status_code == Some(401)
            && auth_provider.is_none()
        {
            fuigo_telemetry::unified_log::warn(
                "auth recovery: sampler 401 not eligible (non-auth error kind)",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "kind": error.kind.as_str(),
                    "status_code": error.status_code,
                })),
            );
        }

        // 4b. Auth 401: one-shot refresh and retry.
        //
        // Devboxes are not special-cased ahead of this
        // They used to be, and a devbox re-mint attempted *before* the refresh authority was wrong twice over
        // It threw away a perfectly good refresh token on any 401
        // Because `try_devbox_recovery` short-circuits on whatever is in memory, it reported success with the bearer the server had just rejected
        // That bearer was resubmitted until the turn's retry budget ran out
        // `try_recover_unauthorized`'s state machine already ends in a devbox mint, in the right place: after disk adoption and the authority
        if auth_recovery_eligible && let Some(ref am) = self.auth_manager {
            // Already parked and still credential-less: re-park without a recovery dispatch.
            // A parked turn makes at most one recovery attempt (the pre-park one): each dispatch spends
            // refresh attempts against the IdP, and repeated failures escalate into a process-wide permanent
            // verdict, so parked cycles must not drive refreshes — the proactive refresh loop owns refresh while parked.
            if park.is_parked() && self.uncharged_401_park_eligible(am, error.credential) {
                return Ok(self.park_uncharged_401(error.credential, true));
            }
            if error.upstream().flux_routed {
                self.refusal_prompt.lock().unwrap().refresh_token();
            }
            if am
                .try_recover_unauthorized(crate::auth::recovery::RecoverySource::Turn)
                .await
            {
                tracing::info!(session_id = %self.session_info.id.0, "auth recovery: sampler 401, recovered, retrying");
                fuigo_telemetry::unified_log::info(
                    "auth recovery: sampler 401, recovered, retrying",
                    Some(self.session_info.id.0.as_ref()),
                    None,
                );
                self.prepare_sampler_for_turn().await;
                return Ok(SamplerFailureRecovery::RefreshAuthAndResubmit {
                    credential: error.credential,
                    store: RecoveredStore::SessionToken,
                });
            }
            tracing::warn!(session_id = %self.session_info.id.0, "auth recovery: sampler 401, refresh failed");
            // `park_enabled` makes a kill-switch flip observable; `credential`
            // distinguishes a Sent/Unknown refusal from a remedy refusal.
            fuigo_telemetry::unified_log::warn(
                "auth recovery: sampler 401, refresh failed",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "park_enabled": self.uncharged_401_park_enabled,
                    "credential": error.credential,
                })),
            );
            // The 401 says nothing about the missing credential (an expired token during a network outage):
            // park instead of failing the turn and losing its work.
            // Do not add `prepare_sampler_for_turn` here — a prepare's refresh would count against the shared escalation budget.
            if self.uncharged_401_park_eligible(am, error.credential) {
                return Ok(self.park_uncharged_401(error.credential, false));
            }
            if error.upstream().flux_routed {
                {
                    let mut prompt = self.refusal_prompt.lock().unwrap();
                    prompt.state = fuigo_sampling_types::refusal::PromptState::Terminal;
                    prompt.wake_exempt = false;
                }
                self.persist_terminal_prompt();
            }
        }

        // 4c. Auth failure or bare 401 on a provider-backed model (gateway 401s can classify under other error kinds).
        if can_resend
            && let Some(ref provider) = auth_provider
            && self.try_provider_401_recovery(provider).await
        {
            self.prepare_sampler_for_turn().await;
            return Ok(SamplerFailureRecovery::RefreshAuthAndResubmit {
                credential: error.credential,
                store: RecoveredStore::AuthProvider,
            });
        }

        // 4d. Bounded resubmit, after the auth arms, before the terminal paths.
        //     Budgeted workflow children stay terminal (guards above)
        // A provider that sent nothing for the whole resend window is asked once more, not again: each resubmit could
        // wait out another idle timeout, which by default is itself longer than the window.
        let silent_past_window = output_retries_left.is_none()
            && transient.step_attempts > 0
            && matches!(
                error.kind,
                SamplingErrorKind::IdleTimeout | SamplingErrorKind::Http
            )
            && transient
                .first_send_at
                .is_some_and(|at| at.elapsed() >= fuigo_sampler::retry::RESEND_WINDOW)
            && !self.unaccepted_output.request_had_output();
        if can_resend
            && !silent_past_window
            && transient_retry_eligible(&error)
            && transient.enabled
        {
            let overloaded = upstream.is_http_overload(&error.message);
            let delay = if overloaded {
                fuigo_sampler::retry::overload_retry_after(&upstream, error.retry_after_secs)
            } else {
                None
            }
            .unwrap_or_else(|| {
                fuigo_sampler::jitter_backoff(transient_backoff_delay(transient.step_attempts))
            });
            // With sampler retries disabled, the shell alone must respect the provider's wait.
            let past_window = overloaded
                && output_retries_left.is_none()
                && !self.unaccepted_output.request_had_output()
                && transient
                    .first_send_at
                    .is_some_and(|at| at.elapsed() + delay > fuigo_sampler::retry::RESEND_WINDOW);
            if transient.budget_remaining(attempts_made) && !past_window {
                // Count intercepted attempts; section 5 sees only the final one.
                if matches!(error.kind, SamplingErrorKind::IdleTimeout) {
                    self.signals_handle().record_idle_timeout();
                }
                return Ok(SamplerFailureRecovery::RetryTransient {
                    upstream: error.upstream(),
                    kind: error.kind,
                    status_code: error.status_code,
                    sends: attempts_made,
                    delay,
                });
            }
            fuigo_telemetry::unified_log::error(
                "shell.turn.transient_retry_exhausted",
                Some(self.session_info.id.0.as_ref()),
                Some(serde_json::json!({
                    "kind": error.kind.as_str(),
                    "status_code": error.status_code,
                    "step_retries_used": transient.step_attempts,
                    "prompt_retries_used": transient.prompt_attempts,
                    "episode_elapsed_ms": transient
                        .episode_start
                        .map_or(0, |s| s.elapsed().as_millis() as u64),
                    "max_retries":
                        transient_display_ceiling(transient.step_attempts, transient.prompt_attempts),
                })),
            );
        }

        // 5. Idle timeout: record it; the generic notification and the fatal error follow.
        if matches!(error.kind, SamplingErrorKind::IdleTimeout) {
            self.signals_handle().record_idle_timeout();
        }

        // 5b. Empty response: log structured context for debugging.
        //     The model completed the stream but produced no visible content
        //     This is common with reasoning-heavy models after a successful tool call
        //     Log the full context so this is diagnosable from telemetry
        if matches!(error.kind, SamplingErrorKind::EmptyResponse) {
            if let Some(ref ctx) = error.empty_response_context {
                tracing::warn!(
                    empty_response = true,
                    empty_reason = ctx.reason.as_str(),
                    had_reasoning = ctx.had_reasoning,
                    content_len = ctx.content_len,
                    tool_call_count = ctx.tool_call_count,
                    completion_tokens = ctx.completion_tokens.unwrap_or(0),
                    reasoning_tokens = ctx.reasoning_tokens.unwrap_or(0),
                    finish_reason = ctx.finish_reason_str(),
                    first_choice_seen = ctx.first_choice_seen,
                    model = %ctx.model,
                    "empty response after retries exhausted: {reason}",
                    reason = ctx.reason,
                );
                // Stamp the doomloop magnitude onto the out-of-band capture
                // `streaming_partial.json` then records reasoning-token volume even when the reasoning text itself was clipped at the byte cap
                // This runs on the turn loop before the turn-end take, so the counts are included when the capture is uploaded
                {
                    let mut cap = self.streaming_turn_capture.lock();
                    cap.reasoning_tokens = ctx.reasoning_tokens;
                    cap.completion_tokens = ctx.completion_tokens;
                    cap.finish_reason = ctx.finish_reason.clone();
                    cap.empty_reason = Some(ctx.reason.as_str().to_owned());
                }
            }
            self.signals_handle().record_error_typed("empty_response");
        }

        // 5c and 5d. Auth diagnostics for sampling failures.
        let auth_mode = self
            .auth_manager
            .as_ref()
            .and_then(|am| am.current_or_expired())
            .map(|a| a.auth_mode)
            .unwrap_or(crate::auth::AuthMode::ApiKey);
        let auth_mode_str = format!("{auth_mode:?}");
        let client_version = fuigo_version::VERSION;

        // 5c. Legacy WebLogin auth: always show a deprecation message regardless of error type.
        if !chatgpt_refusal
            && auth_mode == crate::auth::AuthMode::WebLogin
            && classification.reason != "homeKey"
        {
            let msg = format!(
                "{detailed_message}\n\n\
                 You are using a deprecated authentication method (WebLogin).\n\
                 This auth method is no longer supported and will cause errors.\n\n\
                 To fix: run `fuigo update`, then `fuigo logout`, then `fuigo login` to re-authenticate with OAuth2.\n\n\
                 Version: {client_version}"
            );
            self.log_terminal_failure("legacy_auth", error.status_code, &msg);
            self.notify_sampling_stop(
                crate::extensions::notification::RetryState::Failed {
                    error_type: "legacy_auth".to_string(),
                    message: msg.clone(),
                    upstream: error.upstream(),
                    verdicts: None,
                },
                limit.as_ref(),
            )
            .await;
            return Err(with_limit(prompt_terminal_error(&error, msg, None)));
        }

        // 5d. Enriched error for 404 model-not-found and 401 auth errors.
        //     Includes auth mode, client version, and available models.
        let is_model_404 =
            error.status_code == Some(404) && detailed_message.contains("does not exist");
        let is_auth_401 =
            error.status_code == Some(401) || matches!(error.kind, SamplingErrorKind::Auth);

        // The diagnostics block alone (no leading newline), so a refused destination can compose its own message
        // around it (arm 6) instead of trailing the sampler's status text.
        let diagnostics = if is_model_404 || is_auth_401 {
            let current_model = self
                .chat_state_handle
                .get_sampling_config()
                .await
                .map(|c| c.model)
                .unwrap_or_else(|| "unknown".to_string());

            let available: Vec<String> = self
                .models_manager
                .models()
                .values()
                .map(|m| m.model.clone())
                .collect();

            let mut msg = format!("  Model:     {current_model}");
            msg.push_str(&format!("\n  Auth:      {auth_mode_str}"));
            if let Some(ref provider) = auth_provider {
                msg.push_str(&format!(
                    "\n  Provider:  [auth_provider.{}] (check the provider command and the debug log)",
                    provider.name
                ));
            }
            msg.push_str(&format!("\n  Version:   {client_version}"));
            if available.is_empty() {
                msg.push_str("\n  Available: (none)");
            } else {
                msg.push_str(&format!("\n  Available: {}", available.join(", ")));
            }

            if is_model_404 && !available.iter().any(|m| m == &current_model) {
                msg.push_str(&format!(
                    "\n\n  '{}' is not in your available models.",
                    current_model
                ));
                msg.push_str("\n  Switch models with /model or start a new session.");
            }

            Some(msg)
        } else {
            None
        };
        let detailed_message = match diagnostics.as_deref() {
            Some(diagnostics) => format!("{detailed_message}\n\n{diagnostics}"),
            None => detailed_message,
        };

        // 6. Generic terminal error. Tag context-window overflow distinctly so the
        //    pager can collapse it into one actionable prompt. Structured size
        //    code first, message text as fallback — same order as the
        //    compaction classifiers.
        let error_type = if error
            .error_code
            .as_ref()
            .is_some_and(fuigo_sampling_types::ApiErrorCode::is_size_overflow)
            || fuigo_sampling_types::is_context_length_error(&error.message)
        {
            crate::extensions::notification::CONTEXT_LENGTH_ERROR_TYPE
        } else {
            error.kind.as_str()
        };
        let (error_type, detailed_message) = match self.auth_manager.as_ref() {
            // P42: the shell composes the whole message (remedy, one plain sentence, diagnostics). The sampler's
            // "Unauthorized (401) from …" text is dropped and no status is sent (see below), so no client takes
            // this for a sign-in failure.
            _ if session_withheld => (
                SESSION_WITHHELD_ERROR_TYPE,
                crate::extensions::notification::auth_destination_refused_message(
                    &failed_base_url,
                    diagnostics.as_deref().unwrap_or_default(),
                ),
            ),
            Some(auth_manager) if error_type == "auth" && classification.reason != "homeKey" => {
                self.apply_auth_remedy(
                    &auth_manager.auth_remedy(),
                    detailed_message,
                    error.status_code,
                )
            }
            _ => (error_type, detailed_message),
        };
        self.log_terminal_failure(error_type, error.status_code, &detailed_message);
        // A spent empty-response budget is an exhaustion, like the rate-limit path above: the
        // user watched "(1/3)" and "(2/3)" climb, so the closing line names the attempts it took
        // instead of a bare failure that never mentions the cap. The sampler stamps the count on
        // the error's context; a peer that sent none still made one attempt.
        let terminal_state = match error.kind {
            SamplingErrorKind::EmptyResponse => {
                crate::extensions::notification::RetryState::Exhausted {
                    attempts: error
                        .empty_response_context
                        .as_ref()
                        .and_then(|context| context.attempts)
                        .unwrap_or(1),
                    reason: detailed_message.clone(),
                    is_rate_limited: false,
                    error_type: Some(error_type.to_string()),
                    upstream: error.upstream(),
                    verdicts: None,
                }
            }
            _ => crate::extensions::notification::RetryState::Failed {
                error_type: error_type.to_string(),
                message: detailed_message.clone(),
                upstream: error.upstream(),
                verdicts: None,
            },
        };
        self.notify_sampling_stop(terminal_state, limit.as_ref())
            .await;
        if session_withheld {
            // P42: a refused destination carries no `http_status` (a client keys its re-auth prompt, and the prompt
            // it stashes for a post-login resubmit, off a 401 status) and is not an `auth` kind: signing in again
            // cannot fix a destination.
            let mut data = serde_json::json!({
                "message": detailed_message,
                crate::acp_error::ERROR_KIND_DATA_KEY: SESSION_WITHHELD_ERROR_TYPE,
            });
            crate::sampling::error::add_upstream_data(&mut data, &upstream);
            return Err(
                acp::Error::internal_error().data(crate::acp_error::typed_error_data(
                    Some(data),
                    SESSION_WITHHELD_ERROR_TYPE,
                )),
            );
        }
        Err(with_limit(prompt_terminal_error(
            &error,
            detailed_message,
            error.status_code,
        )))
    }

    async fn wait_for_stream_drain(
        &self,
        request_id: &fuigo_sampler::RequestId,
        stream_drained_rx: tokio::sync::oneshot::Receiver<()>,
        timeout_message: &'static str,
    ) -> StreamDrainOutcome {
        let outcome = stream_drain_outcome(stream_drained_rx).await;
        if outcome == StreamDrainOutcome::TimedOut {
            self.mark_stream_drain_timed_out(request_id);
            tracing::warn!("{timeout_message}");
        }
        outcome
    }

    /// Drive one turn through the sampler, pacing a subagent's 429s via `budget`.
    /// `Parked` resubmits skip every refresh-driving prepare (see the re-park arm);
    /// the wire bearer comes from the live resolver at send time.
    pub(crate) async fn run_turn_via_sampler(
        self: &Arc<Self>,
        mut request: ConversationRequest,
        budget: &mut RateLimitWaitBudget,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
    ) -> Result<SamplerTurnOutcome, acp::Error> {
        // Per-turn auth refresh and sampler config push
        // Mirrors `prepare_chat_completion(false)` from the legacy path
        if !park.is_parked() {
            self.prepare_sampler_for_turn().await;
        }

        request.output_retries = Some(Arc::clone(&transient.output_retries));
        if !budget.can_wait() {
            // Nothing will send this request a second time, so move it into the sampler instead of deep-cloning the whole message history on every main-session turn
            request.prior_sends = transient.sends_used;
            request.first_send_at = transient.first_send_at.map(tokio::time::Instant::into_std);
            return match self.submit_turn_request(request).await {
                Ok(outcome) => Ok(outcome),
                Err(failed) => {
                    transient.output_retries.note_sends(failed.attempts);
                    self.recover_from_sampling_failure(
                        failed.info,
                        failed.attempts,
                        transient,
                        mid_salvage_continuation,
                        park,
                    )
                    .await
                }
            };
        }

        // Sends of this model call so far; the sampler counts them, so what a submission reports is already the running total.
        let mut sends = transient.sends_used;
        // The window of the waits below starts at the first send, not at each one
        let first_send_at = transient
            .first_send_at
            .unwrap_or_else(tokio::time::Instant::now)
            .into_std();
        loop {
            let mut submission = request.clone();
            submission.prior_sends = sends;
            submission.first_send_at = Some(first_send_at);
            match self.submit_turn_request(submission).await {
                Ok(outcome) => {
                    budget.record_submission_accepted();
                    return Ok(outcome);
                }
                Err(FailedSubmission { info, attempts }) => {
                    transient.output_retries.note_sends(attempts);
                    // Past the one send budget no wait helps: the failure is final here
                    let decision = if attempts >= transient.send_cap
                        || !StepSends::can_resend(&transient.output_retries)
                    {
                        RateLimitWaitDecision::Disabled
                    } else {
                        budget.decide(&info)
                    };
                    let RateLimitWaitDecision::Wait { attempt, backoff } = decision else {
                        self.log_rate_limit_budget_spent(decision, &info);
                        return self
                            .recover_from_sampling_failure(
                                info,
                                attempts,
                                transient,
                                mid_salvage_continuation,
                                park,
                            )
                            .await;
                    };
                    sends = attempts;
                    self.notify_rate_limit_wait(attempt, budget, backoff, info.upstream())
                        .await;
                    // Esc cancels a turn by aborting its task, so this await point is itself the cancellation point; no select needed
                    sleep(super::auth_retry::paced(backoff)).await;
                    // A token can expire across minutes of accumulated waits
                    // (parked turns skip it — see `run_turn_via_sampler`).
                    if !park.is_parked() {
                        self.prepare_sampler_for_turn().await;
                    }
                }
            }
        }
    }

    async fn submit_turn_request(
        self: &Arc<Self>,
        mut request: ConversationRequest,
    ) -> Result<SamplerTurnOutcome, FailedSubmission> {
        // P189: a subagent whose root was parked mid-turn blocks here, before its next model call, until unpark
        crate::session::quiesce::wait_model_allowed(self.session_info.id.0.as_ref()).await;
        if request.purpose == fuigo_sampling_types::RequestPurpose::Unknown {
            request.purpose = fuigo_sampling_types::RequestPurpose::Work;
        }
        // Install the per-request stream-drain barrier before submitting so the drainer can acknowledge the fully processed terminal event
        let request_id = fuigo_sampler::RequestId::random();
        let stream_drained_rx = {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.turn_stream_drained
                .lock()
                .insert(request_id.clone(), Some(tx));
            rx
        };

        let request_id_str = request_id.as_str().to_string();
        let collected = {
            let gate_span = region!("turn.sampling_gate", Parent::Inherit);
            // P189: re-check the park AFTER the permit, so a park acknowledged while this call
            // queued for the permit still holds it; give the permit back while waiting for the unpark.
            let _permit = loop {
                crate::session::quiesce::wait_model_allowed(self.session_info.id.0.as_ref()).await;
                let permit = acquire_subagent_sampling_permit(&self.sampling_gate).await;
                if !crate::session::quiesce::is_parked(self.session_info.id.0.as_ref()) {
                    break permit;
                }
                drop(permit);
            };
            gate_span.close();
            let _sampling_span = region!("turn.sampling", Parent::Inherit);
            let accounting = self.unaccepted_output.begin_request(request_id.clone());
            self.sampler_handle
                .submit_and_collect_with_accounting(request_id.clone(), request, Some(accounting))
                .await
        };
        let terminal_event_queued = collected.terminal_event_queued;
        if collected.result.is_err() {
            self.record_cut_request(Some(&request_id));
        }
        let attempts = collected.attempts;
        let recovery_attempts = collected.doom_loop_recovery_attempts;
        let recovery_attempt_count = u32::try_from(recovery_attempts.len()).unwrap_or(u32::MAX);
        {
            // Cancel clears ownership before resetting the tally
            // Holding the ownership lock through reconciliation makes that boundary atomic
            // Either metadata lands before cancel and is then cleared, or cancel wins and this stale result cannot rebook the next turn
            let ownership = self.turn_stream_drained.lock();
            let counted = crate::session::doom_loop_telemetry::reconcile_request_metadata(
                &mut self.doom_loop_turn_tally.lock(),
                ownership.contains_key(&request_id),
                &request_id_str,
                &collected.doom_loop_signals,
                &recovery_attempts,
            );
            for (triggers, aborted_at_chunk) in counted {
                self.signals_handle()
                    .record_doom_loop_recovery_attempt(triggers, aborted_at_chunk);
            }
        }
        match collected.result {
            Ok((response, metrics)) => {
                // Current span is the turn span (this fn is inline-awaited from process_conversation_turn, no own #[instrument])
                let span = tracing::Span::current();
                span.record("request_id", request_id_str.as_str());
                if let Some(ttft) = metrics.time_to_first_token_ms {
                    span.record("ttft_ms", ttft as i64);
                }
                if metrics.attempts > 0 {
                    span.record("attempt", i64::from(metrics.attempts));
                }
                // A rewind/cancel clears ownership and drops the waiter
                // Do not commit that pre-boundary success or its metrics onto the restored turn
                // A real timeout remains fail-open
                if terminal_event_queued {
                    let _drain_span = region!("turn.stream_drain_barrier", Parent::Inherit);
                    if self
                        .wait_for_stream_drain(
                            &request_id,
                            stream_drained_rx,
                            "stream-drain barrier timed out; proceeding to emit tool calls",
                        )
                        .await
                        == StreamDrainOutcome::Revoked
                    {
                        return Err(FailedSubmission {
                            info: revoked_sampling_info(),
                            attempts,
                        });
                    }
                } else if !self.turn_stream_drained.lock().contains_key(&request_id) {
                    return Err(FailedSubmission {
                        info: revoked_sampling_info(),
                        attempts,
                    });
                }

                // The awaited result is authoritative for successful-request accounting once the request survives the turn boundary
                self.record_api_request_time();
                self.signals_handle()
                    .record_inference_metrics(metrics.clone());
                let confident_triggers = self
                    .doom_loop_recovery
                    .map(|policy| policy.confident_triggers(&response.doom_loop_signals))
                    .unwrap_or_default();
                if recovery_attempt_count > 0 && !confident_triggers.is_empty() {
                    let should_record = {
                        // Take the ownership lock, then the tally lock, the same order cancel uses to clear ownership and reset the tally
                        let ownership = self.turn_stream_drained.lock();
                        if ownership.contains_key(&request_id) {
                            let mut tally = self.doom_loop_turn_tally.lock();
                            let inserted = tally.mark_accepted_request(&request_id_str);
                            if inserted {
                                tally.merge_recovery_triggers(&confident_triggers);
                            }
                            inserted
                        } else {
                            false
                        }
                    };
                    if should_record {
                        self.signals_handle()
                            .record_doom_loop_accepted_after_budget(confident_triggers);
                    }
                }
                // A queued terminal event already released ownership when it was acknowledged above
                // Without one, release ownership after authoritative metadata accounting
                if !terminal_event_queued {
                    self.turn_stream_drained.lock().remove(&request_id);
                }
                Ok(SamplerTurnOutcome::Response(
                    Box::new(response),
                    Box::new(metrics),
                ))
            }
            Err(rich_err) => {
                // Detector labels are already merged from the awaited result.
                // Wait briefly for the UI/error event rail, then fail open so a stuck drainer cannot prevent recovery or turn teardown
                let mut original = fuigo_sampler::SamplingErrorInfo::from(&rich_err);
                if collected.provider_veto {
                    original.should_retry = Some(false);
                    original.is_retryable = false;
                }
                let outcome = if terminal_event_queued {
                    self.wait_for_stream_drain(
                        &request_id,
                        stream_drained_rx,
                        "failed-event drain barrier timed out; continuing recovery",
                    )
                    .await
                } else if self
                    .turn_stream_drained
                    .lock()
                    .remove(&request_id)
                    .is_some()
                {
                    StreamDrainOutcome::Acknowledged
                } else {
                    StreamDrainOutcome::Revoked
                };
                Err(FailedSubmission {
                    info: error_after_stream_drain(outcome, original),
                    attempts,
                })
            }
        }
    }

    async fn recover_from_sampling_failure(
        self: &Arc<Self>,
        info: fuigo_sampler::SamplingErrorInfo,
        attempts_made: u32,
        transient: TransientRetryState,
        mid_salvage_continuation: bool,
        park: TurnParkState,
    ) -> Result<SamplerTurnOutcome, acp::Error> {
        // Single funnel for every sampler-call failure.
        super::turn::record_failed_sample_on_turn_span(&tracing::Span::current(), info.kind);
        let vetoed = resubmit_vetoed(&info);
        let output_retries = Arc::clone(&transient.output_retries);
        let recovery = self
            .handle_sampling_failure(
                info,
                attempts_made,
                transient,
                mid_salvage_continuation,
                park,
            )
            .await;
        if recovery.is_err() && vetoed {
            output_retries.stop();
        }
        match recovery? {
            SamplerFailureRecovery::CompactAndResubmit => {
                Ok(SamplerTurnOutcome::CompactAndResubmit)
            }
            SamplerFailureRecovery::RefreshAuthAndResubmit { credential, store } => {
                Ok(SamplerTurnOutcome::RefreshAuthAndResubmit { credential, store })
            }
            SamplerFailureRecovery::RetryTransient {
                kind,
                status_code,
                upstream,
                sends,
                delay,
            } => Ok(SamplerTurnOutcome::RetryTransient {
                kind,
                status_code,
                upstream,
                sends,
                delay,
            }),
        }
    }

    /// Mirror the auth-retry path's `RetryState::Retrying` marker so the paced wait is observable to the client.
    async fn notify_rate_limit_wait(
        &self,
        attempt: u32,
        budget: &RateLimitWaitBudget,
        backoff: Duration,
        upstream: fuigo_sampling_types::error::UpstreamError,
    ) {
        // Debug, not warn: a burst of subagents would otherwise flood the log.
        tracing::debug!(
            attempt,
            delay_ms = backoff.as_millis() as u64,
            "subagent turn rate limited; waiting for sampling capacity"
        );
        // Per-wait unified-log marker so each pause is visible in session logs like auth backoff
        // The terminal give-up alone (the `subagent_rate_limit_exhausted` marker) is not enough
        fuigo_telemetry::unified_log::info(
            "shell.turn.subagent_rate_limit_backoff",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "attempt": attempt,
                "max_attempts": budget.max_attempts(),
                "delay_ms": backoff.as_millis() as u64,
            })),
        );
        // Whole seconds with a one-second floor: a sub-second jittered wait would otherwise render as "waiting 0s"
        let announced = Duration::from_secs(backoff.as_secs_f64().round().max(1.0) as u64);
        self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Retrying {
                attempt,
                max_retries: budget.max_attempts(),
                reason: format!(
                    "Too many requests in flight; waiting {} before trying again",
                    human_duration(announced)
                ),
                error_type: None,
                upstream,
                verdicts: None,
                discard_emitted: false,
                message_id: None,
                stream_start_ms: None,
            },
        ))
        .await;
    }

    fn log_rate_limit_budget_spent(
        &self,
        decision: RateLimitWaitDecision,
        error: &fuigo_sampler::SamplingErrorInfo,
    ) {
        let RateLimitWaitDecision::BudgetSpent { attempts, limit } = decision else {
            return;
        };
        tracing::warn!(
            attempts,
            cause = limit.as_str(),
            retry_after_secs = ?error.retry_after_secs,
            "subagent stopped waiting out rate limits; failing the turn"
        );
        fuigo_telemetry::unified_log::warn(
            "shell.turn.subagent_rate_limit_exhausted",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "attempts": attempts,
                "cause": limit.as_str(),
                "retry_after_secs": error.retry_after_secs,
                "status_code": error.status_code,
            })),
        );
    }

    /// Proactively refresh the auth token if near expiry.
    ///
    /// Session-token path is best-effort: on success, update credentials and return.
    /// On failure, do **not** fall through to the JWT/config.toml branch when the session gate was active; that path is for BYOK JWTs only.
    /// Falling through after a failed session refresh left hard-expired opaque tokens (External/OIDC) on the wire and guaranteed a 401.
    /// Soft failures with a still-usable access token still return here (grace / optimistic send); 401 recovery remains the safety net.
    pub(crate) async fn refresh_token_if_expired(&self) {
        let revision = self.chat_state_handle.sampling_config_revision();
        let Some(config) = self.chat_state_handle.get_sampling_config().await else {
            return;
        };
        self.refresh_token_for_model(&config.model, &config.base_url, revision)
            .await;
    }

    pub(in crate::session) async fn refresh_token_for_model(
        &self,
        model_id: &str,
        base_url: &str,
        revision: u64,
    ) {
        // Every preflight caller, including helper/compaction clients, observes the
        // same prompt boundary; a terminal refusal cannot start another refresh.
        {
            let prompt = self.refusal_prompt.lock().unwrap();
            if prompt.state == fuigo_sampling_types::refusal::PromptState::Terminal
                || prompt.refreshes > 0
            {
                return;
            }
        }
        if let Some(ref am) = self.auth_manager {
            let creds = self.chat_state_handle.get_credentials().await;
            // Gate on the stable classifier, not `creds.auth_type`; this also heals a transient `ApiKey` flip by writing the refreshed token into `creds.api_key` below
            // See `crate::agent::auth_method::session_token_auth_gate`
            if self.chat_state_handle.sampling_config_revision() != revision {
                return;
            }
            // Same condition as the seed guard above, so without this the re-seed puts the key back.
            if self.auth_gate(model_id, base_url).active()
                && ActiveAuthBackend::default().is_fuigo_authority()
            {
                let refreshed = am.auth().await;
                if self.chat_state_handle.sampling_config_revision() != revision {
                    return;
                }
                match refreshed {
                    Ok(auth) => {
                        if creds.api_key.as_deref() != Some(&auth.key) {
                            let mut creds = creds;
                            creds.api_key = Some(auth.key);
                            self.chat_state_handle.update_credentials(creds);
                            // Carry the summary across this refresh only, never across an intervening key change.
                            let updated = self.chat_state_handle.credentials_revision();
                            if let Some((model, previous, Some(login))) =
                                self.turn_summary_origin.borrow_mut().as_mut()
                                && model.as_str() == model_id
                                && auth.login_generation.as_deref() == Some(login.as_str())
                                && previous.wrapping_add(1) == updated
                            {
                                *previous = updated;
                            }
                        }
                        // Re-enable auth-suppressed compact; waiting for a 200 deadlocks over-window
                        self.clear_auth_compact_suppression();
                        return;
                    }
                    Err(e) => {
                        // Session path applied and failed
                        // Never fall through to JWT/config.toml reload (that branch is BYOK-only)
                        // Hard-expired: strip the chat-state seed so default headers cannot carry a dead AT (resolver is wire-valid only)
                        let hard_expired = !am.has_usable_token();
                        if hard_expired && creds.api_key.is_some() {
                            let mut cleared = creds;
                            cleared.api_key = None;
                            self.chat_state_handle.update_credentials(cleared);
                        }
                        tracing::warn!(
                            error = %e,
                            hard_expired,
                            model = %model_id,
                            "auth: preflight token refresh failed"
                        );
                        fuigo_telemetry::unified_log::warn(
                            "auth.preflight.refresh_failed",
                            Some(self.session_info.id.0.as_ref()),
                            Some(serde_json::json!({
                                "error": format!("{e}"),
                                "hard_expired": hard_expired,
                                "model": model_id,
                            })),
                        );
                        return;
                    }
                }
            }
        } else {
            fuigo_telemetry::unified_log::debug(
                "token refresh skipped: no auth manager",
                Some(self.session_info.id.0.as_ref()),
                None,
            );
        }

        // JWT from config.toml: a separate mechanism for BYOK tokens
        use crate::auth::{is_jwt_expired_or_near, parse_jwt_expiration};

        const REFRESH_THRESHOLD: chrono::Duration = chrono::Duration::minutes(5);

        let creds = self.chat_state_handle.get_credentials().await;
        let current_key = creds.api_key;
        if self.chat_state_handle.sampling_config_revision() != revision {
            return;
        }
        // Provider-backed models mint and refresh here so `resolve_credentials` stays cache-only
        if let Some(provider) = self.model_auth_provider(model_id) {
            self.refresh_provider_token_pre_turn(
                &provider,
                current_key.as_deref(),
                model_id,
                revision,
            )
            .await;
            // Provider models carry no session JWT, so skip the JWT refresh below.
            return;
        }

        let Some(ref key) = current_key else { return };

        if crate::auth::launch_credential().is_some_and(|launch| launch.contains(key)) {
            return;
        }

        if !is_jwt_expired_or_near(key, REFRESH_THRESHOLD) {
            if let Some(exp) = parse_jwt_expiration(key) {
                let remaining_secs = (exp - chrono::Utc::now()).num_seconds();
                tracing::debug!(
                    model = %model_id,
                    remaining_secs,
                    "JWT token valid, no refresh needed"
                );
            } else {
                tracing::debug!(
                    model = %model_id,
                    key_len = key.len(),
                    "Token is not a JWT, expiry-based refresh not applicable"
                );
            }
            return;
        }

        // is_jwt_expired_or_near(true) guarantees parse_jwt_expiration is Some
        let remaining_secs =
            parse_jwt_expiration(key).map_or(0, |exp| (exp - chrono::Utc::now()).num_seconds());
        tracing::info!(
            model = %model_id,
            remaining_secs,
            "JWT near expiry, refreshing from config.toml"
        );

        let Some(new_key) = self.reload_api_key_from_config(model_id) else {
            return; // specific failure already logged
        };

        if key == &new_key {
            tracing::warn!(
                model = %model_id,
                "Config.toml returned same token (not yet rotated by external process?)"
            );
            return;
        }

        let new_remaining_secs = parse_jwt_expiration(&new_key)
            .map_or(0, |exp| (exp - chrono::Utc::now()).num_seconds());
        tracing::info!(
            model = %model_id,
            new_remaining_secs,
            key_len = new_key.len(),
            "Refreshed API token from config.toml"
        );

        self.set_chat_api_key(new_key, revision).await;
    }

    fn reload_api_key_from_config(&self, current_model_id: &str) -> Option<String> {
        let raw_config = crate::config::load_effective_config()
            .map_err(|e| tracing::warn!(error = %e, "Failed to reload config"))
            .ok()?;

        let config = crate::agent::config::Config::new_from_toml_cfg(&raw_config)
            .map_err(|e| tracing::warn!(error = %e, "Failed to parse reloaded config.toml"))
            .ok()?;

        let config_model = config
            .config_models
            .iter()
            .find(|(k, v)| v.model.as_deref().unwrap_or(k.as_str()) == current_model_id)
            .map(|(_, v)| v);

        let Some(model) = config_model else {
            tracing::warn!(
                model = %current_model_id,
                available = ?config.config_models.keys().collect::<Vec<_>>(),
                "Model not found in config.toml [model.*]"
            );
            return None;
        };

        let key = crate::agent::config::first_own_credential(
            model.api_key.as_deref(),
            model.env_key.as_ref(),
        );

        if key.is_none() {
            tracing::warn!(
                model = %current_model_id,
                env_key = ?model.env_key,
                "No api_key or env_key resolved for model"
            );
        }

        key
    }

    /// Record the request in flight, for a request that ends without a response: failed or cancelled. It counts as cut
    /// if it was sent and not refused, or if a reply that was not accepted reported usage; that usage is recorded too.
    pub(super) fn record_cut_request(&self, id: Option<&fuigo_sampler::RequestId>) {
        if let Some(accounting) = self.unaccepted_output.take_request(id)
            && (accounting.unknown_liability
                || accounting.usage.is_some()
                || accounting.cost_usd_ticks.is_some())
        {
            self.chat_state_handle
                .record_cut_model_call(None, Some(accounting));
        }
    }

    /// Propagate the model-reported token usage from a turn response into chat state, the per-prompt usage ledger, and per-turn signals.
    ///
    /// This is the only place per-turn `total_tokens` is refreshed in the post-sampler-refactor path.
    /// Without it `state.total_tokens` would stay frozen at the `estimate_conversation_tokens` seed from `ChatState::new`.
    /// That freezes `/context` and corrupts the resume restore that reads `meta.totalTokens` from `updates.jsonl`.
    /// Resetting `estimated_tokens_since_model = 0` here also keeps the preflight-overflow guard accurate against the next turn's tool-result deltas.
    /// `context_total_tokens` is the last attempt's own total: `response.usage` sums every resend for billing, so it overstates the context.
    pub(crate) fn record_response_token_usage(
        &self,
        response: &ConversationResponse,
        api_duration_ms: Option<u64>,
        context_total_tokens: Option<u64>,
    ) {
        let accounting = self.unaccepted_output.take_request(None);
        if let Some(total) = context_total_tokens {
            self.chat_state_handle.record_token_usage(total);
        }
        if let Some(ref u) = response.usage {
            self.tool_context
                .record_task_model_output(u64::from(u.completion_tokens));
            self.chat_state_handle.record_last_turn_usage(u.clone());
            let model = response.assistant().and_then(|a| a.model_id.clone());
            if let Some(accounting) = &accounting {
                self.chat_state_handle
                    .record_billed_model_call(model, accounting, api_duration_ms);
            } else {
                self.chat_state_handle.record_model_call_usage(
                    model,
                    u.clone(),
                    api_duration_ms,
                    response.cost_usd_ticks,
                );
            }
            self.signals_handle()
                .record_token_usage(u.completion_tokens, u.reasoning_tokens);
        } else if self.tool_context.task_output_token_budget.is_some() {
            self.tool_context.fail_task_output_usage_closed();
            self.chat_state_handle
                .mark_usage_incomplete_nowait(true, true);
        } else if self.tool_context.sampler_retry_only_before_output {
            self.chat_state_handle
                .mark_usage_incomplete_nowait(true, true);
        }
        // After the call itself: an attempt of this request was cut, or the stream ended without usage
        if let Some(accounting) = accounting
            && (accounting.unknown_liability
                || (response.usage.is_none() && accounting.cost_usd_ticks.is_some()))
        {
            self.chat_state_handle.record_cut_model_call(
                response.assistant().and_then(|a| a.model_id.clone()),
                response.usage.is_none().then_some(accounting),
            );
        }
    }

    /// Persist one response's items without re-estimating model output when provider usage already includes it.
    pub(super) async fn record_response_items(
        &self,
        items: Vec<ConversationItem>,
        usage_reported: bool,
    ) {
        for item in items {
            match item {
                ConversationItem::Assistant(_) => {
                    self.record_assistant_response(item, usage_reported).await;
                }
                _ if usage_reported => self.chat_state_handle.push_model_output(item),
                _ => self.chat_state_handle.push_tool_result(item),
            }
        }
    }

    pub(super) async fn record_assistant_response(
        &self,
        assistant_item: ConversationItem,
        usage_reported: bool,
    ) {
        self.signals_handle().record_assistant_message();

        // DEBUG: Log the model_id on the assistant item being recorded
        if let ConversationItem::Assistant(ref a) = assistant_item {
            tracing::info!(model_id = ?a.model_id, "DEBUG record_assistant_response model_id");
        }

        if let ConversationItem::Assistant(ref a) = assistant_item
            && let Some(first_call) = a.tool_calls.first()
        {
            tracing::info!("Assistant requested tool call: {}", first_call.id);
        }

        if usage_reported {
            self.chat_state_handle
                .push_assistant_response(assistant_item);
        } else {
            self.chat_state_handle
                .push_unreported_model_output(assistant_item);
        }
    }
}

/// Per-tool precedence: a non-empty `over` wins, else the non-empty `seed`.
fn prefer_non_empty<T>(
    over: Option<T>,
    seed: Option<T>,
    is_empty: impl Fn(&T) -> bool,
) -> Option<T> {
    over.filter(|o| !is_empty(o))
        .or_else(|| seed.filter(|s| !is_empty(s)))
}

/// Acquire the turn-sampling permit for this session, or `None` when the gate is `None` (ungated).
/// A subagent's excess turns queue on `acquire_owned`; the permit releases on drop.
/// The semaphore is never closed, so `.ok()` fails open to ungated for this turn.
async fn acquire_subagent_sampling_permit(
    gate: &Option<Arc<tokio::sync::Semaphore>>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let semaphore = gate.as_ref()?;
    semaphore.clone().acquire_owned().await.ok()
}

/// The cutoff a subagent inherits: a non-empty per-turn `base` wins per tool, else the `seed`.
fn resolve_configured_cutoff(
    seed: Option<fuigo_sampling_types::ToolOverrides>,
    base: Option<&fuigo_sampling_types::ToolOverrides>,
) -> fuigo_sampling_types::ToolOverrides {
    use fuigo_sampling_types::{ToolOverrides, WebSearchOptions, XSearchOptions};
    let ToolOverrides {
        x_search: seed_x,
        web_search: seed_w,
    } = seed.unwrap_or_default();
    let (over_x, over_w) =
        base.map_or((None, None), |b| (b.x_search.clone(), b.web_search.clone()));
    ToolOverrides {
        x_search: prefer_non_empty(over_x, seed_x, XSearchOptions::is_empty),
        web_search: prefer_non_empty(over_w, seed_w, WebSearchOptions::is_empty),
    }
}

/// P121 (K6). The classifier's resolved helper route, kept while the model and catalog it was
/// resolved against stay as they are ([`crate::agent::helper_epoch::EpochCache`]).
struct ClassifierHelper {
    aux: Option<(fuigo_sampler::SamplingClient, String, u64)>,
    unusable: Option<(String, crate::agent::config::HelperModelChoice)>,
    effort: Option<fuigo_sampling_types::ReasoningEffort>,
}

/// FA6 changes only the code of a Flux 401. Every prompt terminal arm keeps
/// the parent's top-level message and composes its own unchanged data.message.
fn prompt_terminal_error(
    error: &fuigo_sampler::SamplingErrorInfo,
    message: String,
    http_status: Option<u16>,
) -> acp::Error {
    let upstream = error.upstream();
    let code = if upstream.flux_routed && upstream.http_status == Some(401) {
        -32000
    } else {
        -32603
    };
    // Parent Error::internal_error() has exactly this JSON-RPC message.
    acp::Error::new(code, "Internal error").data(crate::sampling::error::sampling_error_data(
        message,
        http_status,
        error,
    ))
}

/// P189 (M3): holds every model HTTP request of a session tree at the single dispatch point while the tree is parked.
/// Set on every `SamplerConfig` built for a session or its subagents, so the sampler's own retries and any side call
/// that got past execution admission wait here, just before the request leaves the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallRole {
    Main,
    Side,
}

pub(crate) struct ParkGate {
    session_id: String,
    role: CallRole,
    subagent: bool,
    for_pick: bool,
    launch_token: Option<Arc<crate::auth::AuthManager>>,
    durable: Option<(
        Arc<std::sync::Mutex<super::held_wakes::HeldWakes>>,
        fuigo_session_writer::SessionWriter,
    )>,
}
impl ParkGate {
    pub(crate) fn new(
        session_id: String,
        role: CallRole,
        durable: Option<(
            Arc<std::sync::Mutex<super::held_wakes::HeldWakes>>,
            fuigo_session_writer::SessionWriter,
        )>,
    ) -> Self {
        ParkGate {
            session_id,
            role,
            subagent: false,
            for_pick: false,
            launch_token: None,
            durable,
        }
    }
    /// The call runs on the model the user is switching to, so it may pass before the switch lands.
    pub(crate) fn for_pick(mut self, for_pick: bool) -> Self {
        self.for_pick = for_pick;
        self
    }
    pub(crate) fn for_subagent(mut self, subagent: bool) -> Self {
        self.subagent = subagent;
        self
    }
    pub(crate) fn with_launch_token(
        mut self,
        manager: Option<&Arc<crate::auth::AuthManager>>,
        byok: crate::agent::auth_method::ModelByok,
    ) -> Self {
        if byok != crate::agent::auth_method::ModelByok::Byok
            && crate::auth::launch_credential().is_some_and(|launch| launch.api_key.is_none())
        {
            self.launch_token = manager.cloned();
        }
        self
    }
}

impl fuigo_sampling_types::DispatchGate for ParkGate {
    fn is_subagent(&self) -> bool {
        self.subagent
    }
    fn on_refusal(&self, error: &fuigo_sampling_types::SamplingError) -> bool {
        if self.role == CallRole::Side {
            return false;
        }
        let prompt = REFUSAL_PROMPTS
            .lock()
            .unwrap()
            .get(&self.session_id)
            .and_then(std::sync::Weak::upgrade);
        if let Some(prompt) = prompt {
            let mut prompt = prompt.lock().unwrap();
            let result = error.upstream().classification();
            let eligible = prompt.refreshes == 0
                && result.refresh_eligible(
                    error.upstream().http_status.unwrap_or(0),
                    prompt.refreshable,
                );
            if !eligible && (result.is_terminal() || prompt.refreshes > 0) {
                prompt.state = fuigo_sampling_types::refusal::PromptState::Terminal;
                prompt.wake_exempt = !result.holds_wakes();
                TERMINAL_REFUSALS.lock().unwrap().insert(
                    self.session_id.clone(),
                    fuigo_sampler::SamplingErrorInfo::from(error),
                );
                if !prompt.wake_exempt
                    && let Some((queue, writer)) = &self.durable
                {
                    let mut queue = queue.lock().unwrap();
                    queue.terminal = true;
                    if let Err(error) = queue.save(writer) {
                        tracing::error!(%error, "Could not persist terminal prompt");
                    }
                }
                return true;
            }
        }
        false
    }
    fn check_open(&self) -> fuigo_sampling_types::Result<()> {
        if let Some(manager) = &self.launch_token {
            manager.check_launch_token().map_err(|error| {
                fuigo_sampling_types::SamplingError::auth_unknown(error.to_string())
            })?;
        }
        if !self.for_pick {
            check_own_model(&self.session_id)?;
        }
        check_refusal_dispatch(&self.session_id)
    }
    fn wait_open(&self) -> fuigo_sampling_types::DispatchGateFuture<'_> {
        Box::pin(crate::session::quiesce::wait_model_allowed(
            &self.session_id,
        ))
    }
}

/// The session's dispatch veto, as the web search tool sees it. A refusal of the web search call itself stays
/// nonfatal to the prompt (Side role); only the session's or an ancestor's terminal state closes it.
struct SideModelGate(ParkGate);
impl fuigo_tools::implementations::web_search::client::ModelDispatchGate for SideModelGate {
    fn check_open(&self) -> Result<(), String> {
        fuigo_sampling_types::DispatchGate::check_open(&self.0).map_err(|e| e.to_string())
    }
}
pub(crate) fn side_model_gate(
    session_id: &str,
) -> fuigo_tools::implementations::web_search::client::SharedModelDispatchGate {
    std::sync::Arc::new(SideModelGate(ParkGate::new(
        session_id.to_string(),
        CallRole::Side,
        None,
    )))
}

impl SessionActor {
    /// Whether `error` is the refusal that ended this prompt, as returned by [`Self::end_prompt_on_compaction_refusal`]:
    /// the prompt is terminal and the error is not a compaction failure (those carry `error_kind` "compaction"). The wire form of `upstream` does not carry the Flux routing bit, so it cannot be read back.
    pub(crate) fn is_terminal_prompt_refusal(&self, error: &acp::Error) -> bool {
        crate::sampling::error::error_kind_str_from_error(error) != Some("compaction")
            && self.refusal_prompt.lock().unwrap().state
                == fuigo_sampling_types::refusal::PromptState::Terminal
    }
    /// A compaction call that ends the prompt with a terminal refusal returns that refusal, through the path a
    /// main-call refusal takes, instead of a compaction failure the caller would log before the main request is
    /// blocked with a generic error. Anything else comes back unchanged.
    pub(crate) async fn end_prompt_on_compaction_refusal(
        self: &Arc<Self>,
        failure: acp::Error,
    ) -> acp::Error {
        let Some(info) = TERMINAL_REFUSALS
            .lock()
            .unwrap()
            .remove(&self.session_id_string())
        else {
            return failure;
        };
        let upstream = info.upstream();
        if (!upstream.flux_routed
            && upstream.classification().reason != fuigo_sampling_types::refusal::CHATGPT_SIGN_IN)
            || self.refusal_prompt.lock().unwrap().state
                != fuigo_sampling_types::refusal::PromptState::Terminal
        {
            return failure;
        }
        let transient = TransientRetryState {
            step_attempts: 0,
            prompt_attempts: 0,
            episode_start: None,
            enabled: false,
            sends_used: 0,
            output_retries: Default::default(),
            send_cap: u32::MAX,
            first_send_at: None,
        };
        // Boxed: handle_sampling_failure can itself run a compaction.
        match Box::pin(self.handle_sampling_failure(
            info,
            0,
            transient,
            false,
            TurnParkState::Fresh,
        ))
        .await
        {
            Err(error) => error,
            Ok(_) => failure,
        }
    }

    /// Update the in-memory sampling config's `context_window` after an overflow recovery (mirrors the legacy path's bookkeeping).
    pub(in crate::session) async fn lower_compaction_window(
        &self,
        error: &fuigo_sampler::SamplingErrorInfo,
        cw: u64,
        mut cfg: fuigo_sampling_types::SamplingConfig,
    ) -> fuigo_sampling_types::SamplingConfig {
        if let Some(new_cw) = std::num::NonZeroU64::new(cw)
            && self.compaction.context_window_override.is_none()
            // Only a context-length error can lower a user-selected window.
            && (self.user_window(&cfg).is_none() || compaction::error_names_context_overflow(error))
        {
            let lowered = self.overflow_window(&cfg, new_cw).await;
            if lowered != cfg.context_window {
                cfg.context_window = lowered;
                self.chat_state_handle.update_sampling_config(cfg.clone());
            }
        }
        cfg
    }

    /// [`Self::context_window_after_overflow`], and one warning when it lowers a window the user set.
    pub(in crate::session) async fn overflow_window(
        &self,
        cfg: &fuigo_sampling_types::SamplingConfig,
        server_window: std::num::NonZeroU64,
    ) -> std::num::NonZeroU64 {
        let lowered = self.context_window_after_overflow(cfg, server_window);
        if let Some(text) = self.overflow_warning(cfg, lowered) {
            tracing::warn!("{text}");
            self.send_slash_command_output(&text).await;
        }
        lowered
    }

    /// The one warning for an overflow that lowers a user's window; `None` when nothing was lowered, so a repeat
    /// overflow at the same number stays silent.
    pub(in crate::session) fn overflow_warning(
        &self,
        cfg: &fuigo_sampling_types::SamplingConfig,
        lowered: std::num::NonZeroU64,
    ) -> Option<String> {
        (lowered < cfg.context_window && self.user_window(cfg).is_some()).then(|| {
            format!(
                "context_window {} is above what {} accepted; using {} for this session.",
                cfg.context_window, cfg.model, lowered
            )
        })
    }

    /// The window after a server overflow at `server_window`: a selection that fits stays, a larger one is cleared.
    pub(in crate::session) fn context_window_after_overflow(
        &self,
        cfg: &fuigo_sampling_types::SamplingConfig,
        server_window: std::num::NonZeroU64,
    ) -> std::num::NonZeroU64 {
        // The server's window is a report for the session's pair; the one setter bounds it.
        // It only lowers. An overflow is a hard fact, so it also lowers a user's window, for this session.
        let server_window = if self.user_window(cfg).is_some() {
            server_window
        } else {
            self.runtime_window(cfg, server_window)
        }
        .min(cfg.context_window);
        let selection = crate::session::handle::load_context_window_selection(
            &self.compaction.context_window_selection,
        );
        let Some(selection) = selection.filter(|selection| *selection == cfg.context_window) else {
            return server_window;
        };
        if selection <= server_window {
            return selection;
        }
        self.compaction
            .context_window_selection
            .store(0, std::sync::atomic::Ordering::Relaxed);
        let agent_name = self.agent.borrow().definition().name.clone();
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::CurrentModel {
                respond_to: None,
                model_id: None,
                agent_name: Some(agent_name),
                reasoning_effort: None,
                context_window: Some(None),
            });
        server_window
    }
}

// Weak entries cannot keep actors alive. Bind once per prompt; session/load does not
// reopen the prompt. The same gate protects main, retry, compact, and title dispatches.
type RefusalPrompt = std::sync::Mutex<fuigo_sampling_types::refusal::PromptSM>;
static REFUSAL_PROMPTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, std::sync::Weak<RefusalPrompt>>>,
> = std::sync::LazyLock::new(Default::default);
/// The refusal that ended each session's prompt, kept so a failed inline compaction can end the prompt with the
/// same classified error a main call would have returned. Cleared when the next prompt binds.
static TERMINAL_REFUSALS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, fuigo_sampler::SamplingErrorInfo>>,
> = std::sync::LazyLock::new(Default::default);
/// Whether a session opened by `client` caps stated waits: every client but our own terminal screen does.
pub(crate) fn client_caps_stated_waits(client: fuigo_workspace::permission::ClientType) -> bool {
    use fuigo_workspace::permission::ClientType;
    !matches!(client, ClientType::FuigoTUI | ClientType::FuigoPager)
}

/// Whether the session `id` caps stated waits (see `PromptSM::wait_capped`).
pub(crate) fn session_wait_capped(id: &str) -> bool {
    REFUSAL_PROMPTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .and_then(std::sync::Weak::upgrade)
        .is_some_and(|prompt| prompt.lock().unwrap_or_else(|e| e.into_inner()).wait_capped)
}

pub(crate) fn bind_refusal_prompt(id: &str, prompt: &std::sync::Arc<RefusalPrompt>) {
    TERMINAL_REFUSALS.lock().unwrap().remove(id);
    let mut entries = REFUSAL_PROMPTS.lock().unwrap();
    entries.retain(|_, v| v.strong_count() > 0);
    entries.insert(id.into(), std::sync::Arc::downgrade(prompt));
}
#[allow(
    clippy::result_large_err,
    reason = "SamplingError carries the inline upstream classification; boxing it is a separate refactor"
)]
pub(super) fn check_refusal_dispatch(id: &str) -> fuigo_sampling_types::Result<()> {
    if terminal_refusal(id) {
        return Err(fuigo_sampling_types::SamplingError::InvalidConfiguration(
            "prompt ended with a terminal upstream refusal",
        ));
    }
    Ok(())
}

/// Nothing is sent for a session, or a child of one, that still runs a model in place of its own.
#[allow(
    clippy::result_large_err,
    reason = "SamplingError carries the inline upstream classification; boxing it is a separate refactor"
)]
pub(super) fn check_own_model(id: &str) -> fuigo_sampling_types::Result<()> {
    if crate::session::quiesce::ancestors_including_self(id)
        .iter()
        .any(|id| crate::session::quiesce::awaits_own_model(id))
    {
        return Err(fuigo_sampling_types::SamplingError::InvalidConfiguration(
            "the model of this chat is not available; choose a model first",
        ));
    }
    Ok(())
}

pub(crate) static USER_TURNS: std::sync::LazyLock<tokio::sync::watch::Sender<()>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(()).0);
pub(crate) fn user_turn_cleared_hold() {
    USER_TURNS.send_replace(());
}

pub(crate) fn terminal_refusal(id: &str) -> bool {
    // Rebuilt child samplers keep the dispatch veto of every parent prompt.
    // Their own refusal is still recorded only against their own session.
    for id in crate::session::quiesce::ancestors_including_self(id) {
        let prompt = REFUSAL_PROMPTS
            .lock()
            .unwrap()
            .get(&id)
            .and_then(std::sync::Weak::upgrade);
        if let Some(prompt) = prompt
            && prompt.lock().unwrap().state == fuigo_sampling_types::refusal::PromptState::Terminal
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "sampler_turn_tests.rs"]
mod tests;

#[cfg(test)]
mod stream_drain_tests {
    use super::{StreamDrainOutcome, error_after_stream_drain, stream_drain_outcome};

    #[tokio::test(start_paused = true)]
    async fn acknowledged_barrier_is_distinct_from_revocation() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(()).expect("receiver stays live");
        assert_eq!(
            stream_drain_outcome(rx).await,
            StreamDrainOutcome::Acknowledged
        );

        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(tx);
        assert_eq!(stream_drain_outcome(rx).await, StreamDrainOutcome::Revoked);
    }

    #[tokio::test(start_paused = true)]
    async fn live_stalled_barrier_times_out() {
        let (_tx, rx) = tokio::sync::oneshot::channel();
        assert_eq!(stream_drain_outcome(rx).await, StreamDrainOutcome::TimedOut);
    }

    #[test]
    fn failed_drain_revocation_supersedes_original_error() {
        let original = fuigo_sampler::SamplingErrorInfo {
            kind: fuigo_sampler::SamplingErrorKind::RateLimited,
            status_code: Some(429),
            message: "original sampling failure".to_string(),
            is_retryable: true,
            retry_after_secs: Some(1),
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
        };
        let result = error_after_stream_drain(StreamDrainOutcome::Revoked, original);
        assert_eq!(
            result.message,
            "sampling result revoked by turn cancellation or rewind"
        );
        assert!(!result.is_retryable);
        // A revocation is a cancellation, not an upstream API failure: it must reach the client typed `cancelled`
        assert_eq!(result.kind, fuigo_sampler::SamplingErrorKind::Cancelled);
        assert_eq!(result.status_code, None);
    }
}
