//! This module contains all compaction methods: manual `/compact`, auto-compact threshold checks, and inline auto-compact with auto-continue.
//! It also holds error-recovery compaction, preflight overflow detection, and checkpoint persistence.
//! These methods form a second `impl SessionActor` block that lives alongside the primary one in `acp_session.rs`.
use super::SessionActor;
use super::is_project_instructions;
use crate::agent::credential_scrub::{SwitchControl, switch_summary_error};
use crate::session::acp_session::{CallRole, switch_outcome_unknown};
use crate::session::compaction_config::{
    AsyncCompactionCache, CompactionKey, MAX_CONSECUTIVE_OVERFLOW_COMPACTIONS, SUPPRESS_AUTH,
    SUPPRESS_NONE, SUPPRESS_STICKY, SUPPRESS_TURN, SUPPRESS_UNTIL_SUCCESS,
};
use crate::session::helpers::CompactionStateContext;
use crate::session::helpers::compaction_context::CompactionInputs;
use crate::session::helpers::compaction_context::to_system_reminder;
use crate::session::helpers::session_compact::{
    COMPACT_FAILED_PREFIX, CompactOutput, CompactionOutcome, build_compaction_prompt,
    build_two_pass_compaction_prompt, generate_session_compact, is_context_length_error,
    retain_session_asset_files,
};
use crate::session::persistence::PersistenceMsg;
use crate::session::quiesce;
use crate::session::two_pass::{
    TWO_PASS_DEFAULT_SPLIT_FRACTION, build_two_pass_pass1_history, build_two_pass_pass2_history,
    note_for_two_pass_pass2, split_conversation_for_two_pass,
};
use crate::util::config::CompactionToolChoice;
use agent_client_protocol as acp;
use fuigo_chat_state::compaction_utils::{
    CompactedHistoryInput, CompactionAttempt, build_compacted_history, is_degenerate_summary,
    prepare_conversation_for_verbatim_summarization, sanitize_compacted_history,
};
use fuigo_sampler::retry::StepSends;
use fuigo_sampling_types::{ApiBackend, ConversationItem, SamplingConfig};
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

const SUMMARY_ATTEMPTS: u32 = 3;

/// Prefix on the early-guard failure payloads below; the user-facing normalizer strips it (the renderer prepends its own headline).
const COMPACTION_FAILED_GUARD_PREFIX: &str = "Compaction failed: ";
/// Human-readable "next fire" for a scheduled loop in the compaction reminder.
fn format_loop_next_fire(
    next: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let secs = next.signed_duration_since(now).num_seconds();
    if secs <= 0 {
        return "now".to_string();
    }
    if secs < 60 {
        return format!("in {secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        return format!("in {mins}m");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("in {hours}h");
    }
    next.format("%d %b %H:%M UTC").to_string()
}
/// Default percentage points below the auto-compact threshold at which prefire (background pass-1) starts.
/// The lead gives pass-1 runway to finish before the limit.
/// Override with `FUIGO_PREFIRE_LEAD_PERCENT`.
const DEFAULT_PREFIRE_LEAD_PERCENT: u64 = 10;
fn prefire_lead_percent() -> u64 {
    std::env::var("FUIGO_PREFIRE_LEAD_PERCENT")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_PREFIRE_LEAD_PERCENT)
}
/// Cheap fingerprint of a conversation prefix for prefire NOTE₁ validity.
/// A mismatch means the prefix changed (edit / rewind / branch) since pass-1.
/// The cached NOTE₁ then no longer summarizes the current prefix and must be dropped.
fn fingerprint_prefix(items: &[ConversationItem]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    items.len().hash(&mut h);
    for it in items {
        let tag: u8 = match it {
            ConversationItem::System(_) => 0,
            ConversationItem::User(_) => 1,
            ConversationItem::Assistant(_) => 2,
            ConversationItem::ToolResult(_) => 3,
            ConversationItem::BackendToolCall(_) => 4,
            ConversationItem::Reasoning(_) => 5,
        };
        tag.hash(&mut h);
        it.text_content().hash(&mut h);
        // The text leaves out tool-call arguments and images; an edit to either changes the prefix too.
        let images: &[fuigo_sampling_types::conversation::ContentPart] = match it {
            ConversationItem::Assistant(a) => {
                for call in &a.tool_calls {
                    call.name.hash(&mut h);
                    call.arguments.hash(&mut h);
                }
                &[]
            }
            ConversationItem::User(u) => {
                u.rejected_image_parts.hash(&mut h);
                &u.content
            }
            ConversationItem::ToolResult(t) => {
                t.rejected_image_parts.hash(&mut h);
                &t.images
            }
            _ => &[],
        };
        for part in images {
            if let fuigo_sampling_types::conversation::ContentPart::Image { url } = part {
                url.hash(&mut h);
            }
        }
    }
    h.finish()
}
/// Outcome of a background prefire pass-1 run, recorded on the `session.prefire_pass1` span as `compaction_prefire_outcome`.
/// [`PrefireOutcome::as_str`] values are stable telemetry keys (telemetry/dashboards key off them); don't rename the strings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum PrefireOutcome {
    Cached,
    Disabled,
    DebugFailPass1,
    TooSmall,
    EmptySplit,
    SampleFailed,
    EmptyNote1,
}
impl PrefireOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::Disabled => "disabled",
            Self::DebugFailPass1 => "debug_fail_pass1",
            Self::TooSmall => "too_small",
            Self::EmptySplit => "empty_split",
            Self::SampleFailed => "sample_failed",
            Self::EmptyNote1 => "empty_note1",
        }
    }
}
/// Telemetry from one prefire pass-1 run; recorded onto the `session.prefire_pass1` span by [`SessionActor::run_prefire_pass1`].
/// A `None` field means the run exited before that stage.
struct PrefirePass1Run {
    outcome: PrefireOutcome,
    prefix_len: Option<usize>,
    prefix_est_tokens: Option<u64>,
    pass1_latency_ms: Option<u64>,
    note1_chars: Option<usize>,
}
impl From<PrefireOutcome> for PrefirePass1Run {
    fn from(outcome: PrefireOutcome) -> Self {
        Self {
            outcome,
            prefix_len: None,
            prefix_est_tokens: None,
            pass1_latency_ms: None,
            note1_chars: None,
        }
    }
}
#[cfg(test)]
#[path = "compaction_two_pass_prefire_helper_tests.rs"]
mod two_pass_prefire_helper_tests;
#[derive(Clone)]
pub(super) struct CompactionSettings {
    key: CompactionKey,
    sampling: SamplingConfig,
    sampling_revision: u64,
    catalog_revision: u64,
    summary_limit: u64,
    request_limit: u64,
    flux_trims: bool,
    switch: Option<SwitchSummary>,
    pub(super) legacy_family_switch: bool,
    /// The server just refused the question itself for its size (413).
    size_refused: bool,
}

#[derive(Clone)]
struct SwitchSummary {
    sampler: Box<fuigo_sampler::SamplerConfig>,
    control: Arc<SwitchControl>,
    credentials_revision: u64,
    template: Option<String>,
}

pub(super) struct AutoCompactAttempt {
    pub(super) trigger: AutoCompactTriggerInfo,
    settings: CompactionSettings,
}

impl SessionActor {
    fn summary_usage_recorder(
        &self,
        settings: &CompactionSettings,
    ) -> crate::session::helpers::full_replace_compaction::SummaryUsageRecorder {
        if settings.legacy_family_switch {
            return Arc::new(|_, _, _| {});
        }
        let chat = self.chat_state_handle.clone();
        let current = self.current_prompt_id.clone();
        let prompt =
            crate::session::prompt_scope::PromptScope::current().and_then(|scope| scope.prompt_id);
        Arc::new(move |model, usage, cost| {
            let current = current
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let attributable = prompt.is_some() && prompt == *current;
            chat.record_side_call_usage(model.to_owned(), usage, cost, attributable);
        })
    }

    /// Two-pass is active for this session when the flag resolved on at build and the agent is not one that keeps its single short self-summary.
    pub(crate) fn two_pass_active(&self) -> bool {
        let agent = self.agent.borrow();
        agent.compaction_policy().two_pass_enabled
    }
    /// Run one summarization sample over a fully-built two-pass history.
    /// The prompt is already embedded, so this bypasses the single-pass sampler and calls `generate_session_compact` directly.
    /// Returns `None` on any error so callers fall back to single-pass.
    ///
    /// Agent `RefCell` borrows are only taken for synchronous snapshots (never held across `.await`).
    /// Prefire is `spawn_local` on the same LocalSet as the turn loop.
    /// A long-lived borrow would race with turn/compact/cancel and panic on double-borrow.
    #[cfg(test)]
    async fn two_pass_sample(&self, history: Vec<ConversationItem>) -> Option<CompactOutput> {
        self.sample_two_pass(
            history,
            &self.compaction_sampling_snapshot().await?,
            self.compaction.tool_choice,
            false,
        )
        .await
    }

    async fn sample_two_pass(
        &self,
        history: Vec<ConversationItem>,
        settings: &CompactionSettings,
        tool_choice: CompactionToolChoice,
        idle: bool,
    ) -> Option<CompactOutput> {
        let (sampling_config, client) = self
            .compaction_sampler_for(settings, CallRole::Side, idle)
            .await
            .ok()?;
        let tools = self.side_call_tool_specs().await;
        if over_summary_limit(&history, 0, &tools, settings.summary_limit) {
            tracing::info!(target: "two_pass", limit = settings.summary_limit, "two_pass: request over the limit, not sent");
            return None;
        }
        let compaction_tool_tokens = fuigo_chat_state::estimate_tool_specs_tokens(&tools);
        let wall_clock_budget_secs = self
            .agent
            .borrow()
            .compaction_policy()
            .wall_clock_budget_secs;
        let hosted_tools = self.hosted_tools_for_turn();
        let (cancel, _cancel_scope) = self.compaction.cancel.enter();
        // An idle sample goes out only while its attempt may still go on, and stops on the attempt's own token.
        let cancel = if idle {
            if self.idle_step_stopped() {
                return None;
            }
            self.idle_attempt_token().unwrap_or(cancel)
        } else {
            cancel
        };
        let record = self.summary_usage_recorder(settings);
        let summary = Box::pin(generate_session_compact(
            history,
            compaction_tool_tokens,
            tools,
            hosted_tools,
            client.clone(),
            self.session_info.id.clone(),
            &sampling_config,
            self.inference_idle_timeout,
            wall_clock_budget_secs,
            tool_choice,
            &cancel,
        ));
        match client
            .scope_usage(
                sampling_config.model.clone(),
                false,
                move |model, usage, cost, _| record(model, usage, cost),
                summary,
            )
            .await
        {
            // An idle summary cut off at the output limit is incomplete: it never replaces the conversation.
            Ok(out) if idle && out.truncated => {
                tracing::warn!(
                    stop_reason = out.stop_reason.as_deref().unwrap_or("unknown"),
                    "two_pass: idle summary truncated; not used"
                );
                None
            }
            Ok(out) => Some(out),
            Err(e) => {
                tracing::warn!(error = ?e, "two_pass: summarization sample failed");
                None
            }
        }
    }
    pub(super) fn set_compaction_threshold(
        &self,
        window: u64,
        threshold: crate::session::AutoCompactThreshold,
    ) -> u8 {
        let percent = threshold.effective(window, self.startup_hints.non_interactive);
        self.compaction.threshold_source.replace(threshold);
        self.compaction.threshold_percent.set(percent);
        percent
    }

    /// The display uses the same resolution as an attempt.
    pub(crate) async fn flux_trims(&self) -> bool {
        self.compaction_sampling_snapshot()
            .await
            .is_some_and(|settings| settings.flux_trims)
    }

    fn compaction_settings_changed(&self, settings: &CompactionSettings) -> bool {
        self.chat_state_handle.sampling_config_revision() != settings.sampling_revision
            || self.models_manager.catalog_reload_generation() != settings.catalog_revision
            || if let Some(switch) = &settings.switch {
                self.chat_state_handle.credentials_revision() != switch.credentials_revision
            } else {
                *self.compaction.threshold_source.borrow() != settings.key.source
            }
    }

    async fn raw_compaction_snapshot(&self) -> Option<(SamplingConfig, u64)> {
        loop {
            let revision = self.chat_state_handle.sampling_config_revision();
            let cfg = self.chat_state_handle.get_sampling_config().await?;
            if revision == self.chat_state_handle.sampling_config_revision() {
                return Some((cfg, revision));
            }
        }
    }

    pub(super) async fn compaction_sampling_snapshot(&self) -> Option<CompactionSettings> {
        let (cfg, revision) = self.raw_compaction_snapshot().await?;
        Some(self.compaction_settings(cfg, revision))
    }

    fn compaction_settings(
        &self,
        cfg: SamplingConfig,
        sampling_revision: u64,
    ) -> CompactionSettings {
        let source = self.compaction.threshold_source.borrow().clone();
        self.compaction_settings_for(cfg, sampling_revision, source, false)
    }

    fn compaction_settings_for(
        &self,
        cfg: SamplingConfig,
        sampling_revision: u64,
        source: crate::session::AutoCompactThreshold,
        switching: bool,
    ) -> CompactionSettings {
        let catalog_revision = self.models_manager.catalog_reload_generation();
        let catalog_key = source.catalog_key.clone().unwrap_or_else(|| {
            let requested = acp::ModelId::new(cfg.model.clone());
            self.models_manager
                .catalog_key(&requested)
                .unwrap_or(requested)
        });
        let window = cfg.context_window.get();
        let user_set = self.models_manager.flux_trims_for_threshold(
            &cfg.base_url,
            &cfg.model,
            window,
            source.catalog_key.as_ref().map(|_| source.user_percent),
        );
        let flux_trims = user_set.is_some();
        let flux_cap = user_set == Some(false);
        let resolved = source.effective(window, self.startup_hints.non_interactive);
        if !switching {
            self.compaction.threshold_percent.set(resolved);
            self.compaction.flux_cap.set(flux_cap);
        }
        let threshold = if flux_cap {
            resolved.min(crate::util::config::FLUX_AUTO_COMPACT_THRESHOLD_PERCENT)
        } else {
            resolved
        };
        let density = self.compaction.density.borrow();
        let (estimate, counted) = density
            .as_ref()
            .filter(|(model, estimate, _)| !switching && cfg.model == *model && *estimate > 0)
            .map_or((1, 1), |(_, estimate, counted)| (*estimate, *counted));
        let request_limit = window.saturating_mul(estimate) / counted.max(estimate).max(1);
        let summary_limit = if flux_trims {
            (window.saturating_mul(80) / 100).saturating_mul(estimate)
                / counted.max(estimate).max(1)
        } else {
            window
        };
        CompactionSettings {
            key: CompactionKey {
                catalog_key,
                model: cfg.model.clone(),
                base_url: cfg.base_url.clone(),
                effort: cfg.reasoning_effort,
                window,
                threshold,
                source,
            },
            sampling: cfg,
            sampling_revision,
            catalog_revision,
            summary_limit,
            request_limit,
            flux_trims,
            switch: None,
            legacy_family_switch: false,
            size_refused: false,
        }
    }

    /// [`Self::compaction_sampler`]; for an idle attempt its waits (a park, a token refresh) give way to the attempt's
    /// own token, so a returning user never waits on them (REVIEW-2 item 10).
    async fn compaction_sampler_for(
        &self,
        settings: &CompactionSettings,
        role: CallRole,
        idle: bool,
    ) -> Result<(fuigo_sampler::SamplerConfig, fuigo_sampler::SamplingClient), acp::Error> {
        if let Some(switch) = &settings.switch {
            let config = (*switch.sampler).clone();
            let client = fuigo_sampler::SamplingClient::new(config.clone())
                .map_err(|error| self.to_acp_error(error))?;
            return Ok((config, client));
        }
        let Some(token) = idle.then(|| self.idle_attempt_token()).flatten() else {
            return self.compaction_sampler(settings, role).await;
        };
        #[cfg(test)]
        {
            let hold = self.compaction.idle.hold_before_sampler.take();
            if let Some((reached, release)) = hold {
                let _ = reached.send(());
                let _ = release.await;
            }
        }
        tokio::select! {
            biased;
            _ = token.cancelled() => {
                Err(crate::session::helpers::session_compact::CompactFailure::cancelled_error())
            }
            sampler = self.compaction_sampler(settings, role) => sampler,
        }
    }
    async fn compaction_sampler(
        &self,
        settings: &CompactionSettings,
        role: CallRole,
    ) -> Result<(fuigo_sampler::SamplerConfig, fuigo_sampler::SamplingClient), acp::Error> {
        crate::session::quiesce::wait_model_allowed(self.session_info.id.0.as_ref()).await;
        self.refresh_token_for_model(
            &settings.key.model,
            &settings.key.base_url,
            settings.sampling_revision,
        )
        .await;
        let creds = self.chat_state_handle.get_credentials().await;
        // Credentials can change with the destination. Use them only with the snapshot they belong to.
        if self.compaction_settings_changed(settings) {
            return Err(crate::acp_error::compaction(
                "Compaction settings changed before sampling",
            ));
        }
        let config = self
            .reconstruct_full_config_from(
                settings.sampling.clone(),
                creds,
                role,
                settings.key.threshold,
                None,
            )
            .await;
        let client =
            fuigo_sampler::SamplingClient::new(config.clone()).map_err(|e| self.to_acp_error(e))?;
        Ok((config, client))
    }

    /// Prefire starts at threshold minus lead, with a floor at three quarters of the threshold.
    pub(super) fn should_prefire(
        &self,
        settings: &CompactionSettings,
        estimated_total: u64,
    ) -> bool {
        if self.compaction.is_suppressed()
            || crate::session::storage::jsonl::load_repair::backup_is_owed(&self.session_info)
        {
            return false;
        }
        let threshold = u64::from(settings.key.threshold);
        let start_pct = threshold
            .saturating_sub(prefire_lead_percent())
            .max(threshold * 3 / 4);
        fuigo_token_estimation::exceeds_threshold(
            estimated_total,
            settings.key.window,
            start_pct as u8,
        )
    }

    #[cfg(test)]
    pub(crate) async fn should_prefire_two_pass(&self) -> bool {
        self.compaction_pressure()
            .await
            .is_some_and(|(settings, estimated)| self.should_prefire(&settings, estimated))
    }
    /// Background pass-1: summarize the ~95% prefix into NOTE₁ and cache it for a later pass-2 apply.
    /// Always releases the in-flight guard.
    /// Spawned via `spawn_local` from the turn loop; reads a conversation snapshot and does not mutate session state.
    /// The span makes speculative pass-1 spend measurable (hit rate, wasted input tokens) ahead of the fleet-wide ramp.
    #[tracing::instrument(
        name = "session.prefire_pass1",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            compaction_prefire_outcome = tracing::field::Empty,
            compaction_pass1_latency_ms = tracing::field::Empty,
            compaction_prefire_prefix_len = tracing::field::Empty,
            compaction_prefire_prefix_est_tokens = tracing::field::Empty,
            compaction_prefire_note1_chars = tracing::field::Empty,
        )
    )]
    /// Returns the outcome, so idle compaction can tell a failed pass-1 from one that had nothing to do.
    pub(super) async fn run_prefire_pass1(
        self: &Arc<Self>,
        settings: &CompactionSettings,
        tool_choice: CompactionToolChoice,
        idle: bool,
    ) -> PrefireOutcome {
        struct InFlightGuard<'a>(&'a crate::session::compaction_config::PrefireState);
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.finish();
            }
        }
        let _guard = InFlightGuard(&self.compaction.prefire);
        let run = self
            .run_prefire_pass1_inner(settings, tool_choice, idle)
            .await;
        let span = tracing::Span::current();
        span.record("compaction_prefire_outcome", run.outcome.as_str());
        if let Some(v) = run.prefix_len {
            span.record("compaction_prefire_prefix_len", v as i64);
        }
        if let Some(v) = run.prefix_est_tokens {
            span.record("compaction_prefire_prefix_est_tokens", v as i64);
        }
        if let Some(v) = run.pass1_latency_ms {
            span.record("compaction_pass1_latency_ms", v as i64);
        }
        if let Some(v) = run.note1_chars {
            span.record("compaction_prefire_note1_chars", v as i64);
        }
        run.outcome
    }
    async fn run_prefire_pass1_inner(
        self: &Arc<Self>,
        settings: &CompactionSettings,
        tool_choice: CompactionToolChoice,
        idle: bool,
    ) -> PrefirePass1Run {
        if !self.two_pass_active() {
            return PrefireOutcome::Disabled.into();
        }
        if std::env::var("FUIGO_DEBUG_TWO_PASS_FAIL_PASS1")
            .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        {
            tracing::info!(
                target: "two_pass",
                "two_pass: DEBUG FUIGO_DEBUG_TWO_PASS_FAIL_PASS1 — prefire pass1 produces no cache"
            );
            return PrefireOutcome::DebugFailPass1.into();
        }
        let conversation = self.chat_state_handle.get_conversation().await;
        if conversation.len() < 4 {
            return PrefireOutcome::TooSmall.into();
        }
        let split = split_conversation_for_two_pass(&conversation, TWO_PASS_DEFAULT_SPLIT_FRACTION);
        if split.prefix.is_empty() || split.tail.is_empty() {
            return PrefireOutcome::EmptySplit.into();
        }
        let strips = settings.sampling.api_backend == ApiBackend::Messages;
        let prefix_prepared =
            prepare_conversation_for_verbatim_summarization(split.prefix.to_vec(), strips);
        let prefix_est_tokens = prefix_prepared
            .iter()
            .map(fuigo_chat_state::estimate_item_tokens)
            .sum::<u64>();
        let prompt = build_two_pass_compaction_prompt(None);
        let pass1_history = build_two_pass_pass1_history(&prefix_prepared, &prompt);
        let started = std::time::Instant::now();
        let out = self
            .sample_two_pass(pass1_history, settings, tool_choice, idle)
            .await;
        let pass1_latency_ms = started.elapsed().as_millis() as u64;
        let attempted = |outcome: PrefireOutcome, note1_chars: Option<usize>| PrefirePass1Run {
            outcome,
            prefix_len: Some(split.split_idx),
            prefix_est_tokens: Some(prefix_est_tokens),
            pass1_latency_ms: Some(pass1_latency_ms),
            note1_chars,
        };
        let Some(out) = out else {
            return attempted(PrefireOutcome::SampleFailed, None);
        };
        let note1 = note_for_two_pass_pass2(&out.content);
        if note1.trim().is_empty() {
            return attempted(PrefireOutcome::EmptyNote1, None);
        }
        let note1_chars = note1.chars().count();
        let cache = AsyncCompactionCache {
            note1,
            prefix_len: split.split_idx,
            fingerprint: fingerprint_prefix(&conversation[..split.split_idx]),
            settings: settings.key.clone(),
            pass1_latency_ms,
        };
        tracing::info!(
            target: "two_pass",
            prefix_len = cache.prefix_len,
            pass1_latency_ms = cache.pass1_latency_ms,
            "two_pass: prefire pass1 cached NOTE1"
        );
        self.compaction.prefire.store(cache);
        attempted(PrefireOutcome::Cached, Some(note1_chars))
    }
    /// Pass-2 apply: summarize the cached NOTE₁, the recent tail, and the special prompt into the final summary and return its `CompactOutput`.
    /// Runs only when a valid cached NOTE₁ exists for the current conversation.
    /// Returning `None` means the caller runs the single-pass path.
    ///
    /// **telemetry:** the returned `CompactOutput` stream timings land on `compaction_ttft_ms` / `compaction_stream_ms` (`session.compact_inner`).
    /// Those reflect **user-visible sync wait only**:
    /// - background pass-1 that already finished before compact is *not* included (prefire hid that cost);
    /// - if pass-1 is still in flight we **do** add that await into `ttft_ms` (first token of the final summary), because the user is blocked on it;
    /// - `stream_ms` / `delta_count` / `itl_max_ms` are always pass-2 only (the only sample that streams the successor-visible summary).
    async fn try_two_pass_pass2_apply(
        &self,
        user_context: Option<&str>,
        strips_reasoning: bool,
        settings: &CompactionSettings,
        idle: bool,
    ) -> Option<CompactOutput> {
        if !self.two_pass_active() {
            return None;
        }
        let mut prefire_waited_ms = 0u64;
        if let Some(handle) = self.compaction.prefire.take_handle() {
            let was_in_flight = self.compaction.prefire.is_in_flight();
            let waited = std::time::Instant::now();
            let _ = handle.await;
            if was_in_flight {
                prefire_waited_ms = waited.elapsed().as_millis() as u64;
                tracing::Span::current()
                    .record("compaction_prefire_waited_ms", prefire_waited_ms as i64);
                tracing::info!(
                    target: "two_pass",
                    wait_ms = prefire_waited_ms,
                    "two_pass: waited for in-flight prefire pass1 before pass2"
                );
            }
        }
        // With only one summary left, use the single pass that can report its failure.
        if StepSends::summary_room() < 2 {
            return None;
        }
        let cache = self.compaction.prefire.take()?;
        let live = self.chat_state_handle.get_conversation().await;
        if cache.prefix_len == 0
            || cache.prefix_len > live.len()
            || cache.settings != settings.key
            || fingerprint_prefix(&live[..cache.prefix_len]) != cache.fingerprint
        {
            tracing::Span::current().record("compaction_prefire_stale", true);
            tracing::info!(
                target: "two_pass",
                "two_pass: cached NOTE1 stale or model changed; falling back to single-pass"
            );
            // The history moved on under an idle attempt: nothing failed, so it is skipped.
            if idle {
                self.compaction.idle.skip.set(Some("skipped_stale"));
            }
            return None;
        }
        let prefix = &live[..cache.prefix_len];
        let tail = &live[cache.prefix_len..];
        let prepared_tail =
            prepare_conversation_for_verbatim_summarization(tail.to_vec(), strips_reasoning);
        let prompt = build_two_pass_compaction_prompt(user_context);
        let pass2_history =
            build_two_pass_pass2_history(prefix, &prepared_tail, &cache.note1, &prompt);
        let started = std::time::Instant::now();
        // An idle apply never offers tools: a reply that calls one yields no summary and turns idle compaction off.
        let tool_choice = if idle {
            CompactionToolChoice::None
        } else {
            self.compaction.tool_choice
        };
        let sampled = self
            .sample_two_pass(pass2_history, settings, tool_choice, idle)
            .await;
        // A cancelled pass-2 keeps the pass-1 spend for the next compaction; so does a failed idle one, which ends there.
        let restore = sampled.is_none() && (idle || self.compaction.cancel.is_cancelled());
        if restore && !self.compaction_settings_changed(settings) {
            self.compaction.prefire.store(cache.clone());
        }
        let mut out = sampled?;
        if is_degenerate_summary(&out.content) {
            tracing::Span::current().record("compaction_prefire_stale", true);
            tracing::info!(
                target: "two_pass",
                "two_pass: pass2 summary empty/degenerate; falling back to single-pass"
            );
            if idle {
                self.compaction.prefire.store(cache);
            }
            return None;
        }
        let pass2_latency_ms = started.elapsed().as_millis() as u64;
        if prefire_waited_ms > 0 {
            out.ttft_ms = Some(out.ttft_ms.unwrap_or(0).saturating_add(prefire_waited_ms));
        }
        let span = tracing::Span::current();
        span.record("compaction_two_pass_used", true);
        span.record("compaction_prefire_hit", true);
        span.record("compaction_pass2_latency_ms", pass2_latency_ms as i64);
        tracing::info!(
            target: "two_pass",
            prefix_len = cache.prefix_len,
            tail_len = tail.len(),
            prefire_waited_ms,
            pass2_latency_ms,
            pass1_bg_latency_ms = cache.pass1_latency_ms,
            "two_pass: pass2 applied cached NOTE1 (prefire hit)"
        );
        Some(out)
    }
}
pub(crate) struct AutoCompactTriggerInfo {
    pub tokens_used: u64,
    pub context_window: u64,
    pub percentage: u8,
    /// Started by idle compaction (`compaction_idle.rs`): no tools in either pass, no single-pass fallback, and a
    /// cancel is quiet (no `AutoCompactCancelled`, no suppression).
    pub idle: bool,
}
impl CompactionSettings {
    pub(super) fn attempt(self, tokens_used: u64) -> AutoCompactAttempt {
        let context_window = self.key.window;
        AutoCompactAttempt {
            trigger: AutoCompactTriggerInfo {
                tokens_used,
                context_window,
                percentage: fuigo_token_estimation::usage_percentage_u8(
                    tokens_used,
                    context_window,
                ),
                idle: false,
            },
            settings: self,
        }
    }
}

/// The one check before a summary request is sent. `prompt_tokens` is for a prompt that is not in `items` yet.
fn over_summary_limit(
    items: &[ConversationItem],
    prompt_tokens: u64,
    tools: &[fuigo_sampling_types::ToolSpec],
    limit: u64,
) -> bool {
    prompt_tokens + fuigo_chat_state::estimate_request_tokens(items, tools) > limit
}
/// Room left for directives and overlays added after fitting the retained results.
const POST_FIT_HEADROOM_TOKENS: u64 = 2_048;

/// What is left of the request for the unread tail beside `head` (the compacted history so far) and the tools: the one
/// calculation of the check before the paid second pass and of the fit after it. Before payment `head` is only what is
/// known by then (the system message), so that check never refuses what the fit would accept.
fn unseen_tail_room(
    settings: &CompactionSettings,
    head: &[ConversationItem],
    tool_tokens: u64,
) -> u64 {
    settings
        .request_limit
        .min(settings.summary_limit)
        .saturating_sub(
            fuigo_chat_state::estimate_request_tokens(head, &[])
                + tool_tokens
                + POST_FIT_HEADROOM_TOKENS,
        )
}
/// The "always fits" lossy summarization budget (~70% of window, minus tool definitions); shared by the ladder's Lossy step and the cold Lossy start.
fn lossy_input_budget(context_window: u64, tool_tokens: u64) -> u64 {
    (context_window.saturating_mul(7) / 10).saturating_sub(tool_tokens)
}
/// Why auto-compaction was suppressed after a deterministic failure.
/// [`SuppressReason::as_str`] is a stable telemetry value (BQ/OTLP/dashboards key off it); don't rename the strings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SuppressReason {
    CreditBlock,
    Size,
    Auth,
    Schema,
    Other,
}
impl SuppressReason {
    fn as_str(self) -> &'static str {
        match self {
            SuppressReason::CreditBlock => "credit_block",
            SuppressReason::Size => "size",
            SuppressReason::Auth => "auth",
            SuppressReason::Schema => "schema",
            SuppressReason::Other => "other",
        }
    }
    /// Suppression scope for this reason:
    /// - `size` and `schema` get [`SUPPRESS_STICKY`]: cleared only on a context-budget change.
    /// - `credit_block` gets [`SUPPRESS_UNTIL_SUCCESS`]: wait for a model `200`.
    /// - `auth` gets [`SUPPRESS_AUTH`]: cleared on login/token refresh, not on a `200` (an over-window session never gets one).
    /// - `other` gets [`SUPPRESS_TURN`]: optimistic per-turn retry.
    fn suppress_state(self) -> u8 {
        match self {
            SuppressReason::Size | SuppressReason::Schema => SUPPRESS_STICKY,
            SuppressReason::CreditBlock => SUPPRESS_UNTIL_SUCCESS,
            SuppressReason::Auth => SUPPRESS_AUTH,
            SuppressReason::Other => SUPPRESS_TURN,
        }
    }
}
/// Splice the preserved prefix (`conversation[0..prefix_len]`) onto the compacted suffix, dropping the suffix's leading System.
/// If the prefix already has an AGENTS.md item, drop the suffix's re-injected AGENTS.md too (else the model sees it twice).
/// A tagged item outside the prefix is a folder-trust delivery, which holds more than the prefix does, so it keeps the
/// fresh copy. While a head is withheld only the tag counts: a user message can carry the legacy text.
/// Returns `Err(compacted_history)` unchanged when `prefix_len` is 0 or out of range.
///
/// `child_files` is the child's own reminder files as `(path, content)`, given only for a child that has a reminder and
/// has not relocated. Outside a withheld head, a pin whose harness-rendered prefix provably holds every one of those files
/// (by raw-source digest, with each span verified) also counts as holding the reminder.
pub(super) fn preserve_inherited_prefix(
    conversation: &[ConversationItem],
    compacted_history: Vec<ConversationItem>,
    prefix_len: usize,
    child_files: Option<&[(String, String)]>,
) -> Result<Vec<ConversationItem>, Vec<ConversationItem>> {
    if prefix_len == 0 || prefix_len > conversation.len() {
        return Err(compacted_history);
    }
    let inherited = &conversation[..prefix_len];
    let tagged = |item: &ConversationItem| {
        matches!(item, ConversationItem::User(user)
            if user.synthetic_reason == Some(fuigo_sampling_types::SyntheticReason::ProjectInstructions))
    };
    // A1's proof covers only the reminder the harness tagged, so on that path alone only tagged items are dropped; an
    // untagged item that merely starts with the legacy opener (e.g. a custom compaction prefix) is kept.
    let (prefix_holds_reminder, pin_duplicate) = if conversation
        .iter()
        .any(ConversationItem::project_files_withheld)
    {
        (inherited.iter().any(tagged), false)
    } else if inherited.iter().any(is_project_instructions) {
        (true, false)
    } else {
        (false, pin_rules_duplicate(inherited.get(1), child_files))
    };
    let no_fresh_delivery = !conversation[prefix_len..].iter().any(tagged);
    let drop_reinjected_agents_md = prefix_holds_reminder && no_fresh_delivery;
    let drop_tagged_duplicate = pin_duplicate && no_fresh_delivery;
    let mut preserved = inherited.to_vec();
    let child_items = compacted_history
        .into_iter()
        .skip_while(|i| matches!(i, ConversationItem::System(_)))
        .filter(|i| {
            !((drop_reinjected_agents_md && is_project_instructions(i))
                || (drop_tagged_duplicate && tagged(i)))
        });
    preserved.extend(child_items);
    Ok(preserved)
}
/// A1's `child_files`: the child's own reminder files as `(path, content)`, only for a child that has a reminder and has
/// not relocated (`cwd_generation == 0`).
pub(super) fn a1_child_files(
    cwd_generation: u64,
    has_reminder: bool,
    files: &[fuigo_agent::prompt::agents_md::AgentConfigFile],
) -> Option<Vec<(String, String)>> {
    (cwd_generation == 0 && has_reminder).then(|| {
        files
            .iter()
            .map(|file| (file.file_path.clone(), file.content.clone()))
            .collect()
    })
}
/// A1: the pin's prefix (index 1) is a harness render from a trusted list whose marks all verify, and every child file's
/// raw-source digest equals some mark's. Only the typed provenance decides; no text is searched.
pub(super) fn pin_rules_duplicate(
    pin_prefix: Option<&ConversationItem>,
    child_files: Option<&[(String, String)]>,
) -> bool {
    let Some(ConversationItem::User(user)) = pin_prefix else {
        return false;
    };
    let Some(fuigo_sampling_types::InstructionProvenance::HarnessPrefix(marks)) =
        &user.instruction_provenance
    else {
        return false;
    };
    let Some(files) = child_files.filter(|files| !files.is_empty()) else {
        return false;
    };
    let Some(fuigo_sampling_types::ContentPart::Text { text }) = user.content.first() else {
        return false;
    };
    let spans_verify = marks.iter().all(|mark| {
        let (start, end) = (mark.start as usize, mark.end as usize);
        start <= end
            && text.get(start..end).is_some_and(|bytes| {
                fuigo_agent::prompt::agents_md::span_digest(bytes) == mark.span_digest
            })
    });
    spans_verify
        && files.iter().all(|(path, content)| {
            let digest = fuigo_agent::prompt::agents_md::rule_source_digest(path, content);
            marks.iter().any(|mark| mark.source_digest == digest)
        })
}
/// Project the token count a re-pinned (preserved) history would reseed to.
/// The release decision then compares against the same threshold the auto-compact trigger applies next turn.
/// This only APPROXIMATES the reseed done by `fuigo-chat-state` `replace_conversation`, the authority.
/// It divides by the current conversation estimate, not the reseed's frozen `estimate_at_last_response`.
/// The conversation only grows, so this under-estimates the reseed (a lower bound) and can lean toward preserve.
fn project_preserved_reseed_tokens(
    preserved_estimate: u64,
    tokens_before: u64,
    full_conv_estimate: u64,
) -> u64 {
    let ratio = tokens_before as f64 / full_conv_estimate.max(1) as f64;
    ((preserved_estimate as f64 * ratio).round() as u64).min(tokens_before)
}
impl SessionActor {
    /// Where the transcript would be, without asking the filesystem: callers on a hot path do the `exists()` themselves, off the actor's thread.
    pub(crate) fn transcript_path(&self) -> std::path::PathBuf {
        crate::session::persistence::session_dir(&self.session_info).join("updates.jsonl")
    }
    /// Path to the raw `updates.jsonl` transcript if it exists, else `None`.
    /// `pub(crate)` so the `Transcript`-mode dispatch in `compaction_segments` and transcript-location pointers can both reuse it.
    ///
    /// The `path.exists()` guard keeps the pointer safe when a session (e.g. a nested sub-agent) never wrote one.
    pub(crate) fn get_transcript_path(&self) -> Option<String> {
        let path = self.transcript_path();
        if path.exists() {
            Some(path.to_string_lossy().into_owned())
        } else {
            None
        }
    }
    /// Why a compaction cannot run now, when a load-time repair of this session still owes its `.pre-repair` backup: the
    /// compaction's rewrite of `chat_history.jsonl` would be refused (P96). Asking retries the backup. Every caller asks
    /// BEFORE it sends anything to the model (the memory-save request, the prefire pass, the summary), so nothing is
    /// spent on a compaction that will be refused (P123, K14).
    fn compaction_refusal(&self) -> Option<String> {
        crate::session::storage::jsonl::load_repair::history_rewrite_refusal(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            "compact the conversation",
        )
    }
    /// Increment the compaction counter and launch a pre-compaction memory flush.
    ///
    /// The counter is incremented before the flush check so the once-per-cycle guard does not suppress the first eligible flush.
    async fn maybe_pre_compaction_flush(
        self: &Arc<Self>,
        total_tokens: u64,
        settings: &CompactionSettings,
        trigger: &'static str,
    ) {
        let compaction_count = self
            .compaction
            .count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if StepSends::summary_room() <= SUMMARY_ATTEMPTS
            || !self.agent.borrow().compaction_policy().memory_flush_enabled
        {
            return;
        }
        let last_flush = self
            .memory
            .last_flush_compaction
            .load(std::sync::atomic::Ordering::Relaxed);
        if fuigo_memory::flush::should_flush(
            total_tokens,
            settings.key.window,
            settings.key.threshold,
            &self.memory.flush_config,
            last_flush,
            compaction_count,
        ) {
            let snapshot = self.snapshot_memory_flush_state().await;
            let step = StepSends::background(SUMMARY_ATTEMPTS + 1);
            tokio::task::spawn_local(step.scope({
                let session = self.clone();
                async move {
                    if session.run_memory_flush(trigger, Some(snapshot)).await {
                        session
                            .memory
                            .last_flush_compaction
                            .store(compaction_count, std::sync::atomic::Ordering::Relaxed);
                    }
                }
            }));
        }
    }
    /// Tag the current `session.compact` span with `mode` (and `detail`, for `segments`), the A/B variant key for grouping outcomes in telemetry.
    fn record_compaction_variant(&self) {
        let mode = self.compaction.compaction_mode;
        let span = tracing::Span::current();
        span.record("mode", tracing::field::display(mode));
        if let Some(detail) = mode.segment_detail() {
            span.record("detail", tracing::field::display(detail));
        }
    }
    /// Handle a manual `/compact`: summarize the conversation so the context shrinks.
    pub(crate) async fn run_compact(
        self: &Arc<Self>,
        user_context: Option<String>,
    ) -> Result<(), acp::Error> {
        StepSends::run_compaction(self.run_manual_compact(user_context)).await
    }
    #[tracing::instrument(
        name = "session.compact",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            trigger = "manual",
            mode = tracing::field::Empty,
            detail = tracing::field::Empty,
            pre_tokens = tracing::field::Empty,
            post_tokens = tracing::field::Empty,
            success = tracing::field::Empty,
            error = tracing::field::Empty,
        )
    )]
    async fn run_manual_compact(
        self: &Arc<Self>,
        user_context: Option<String>,
    ) -> Result<(), acp::Error> {
        let (_cancel, _cancel_scope) = self.compaction.cancel.enter();
        self.record_compaction_variant();
        let total_tokens = self.chat_state_handle.get_total_tokens().await;
        tracing::Span::current().record("pre_tokens", total_tokens as i64);
        if self.compaction.ineffective.borrow().is_some() {
            self.clear_sticky_compaction_suppression();
        }
        let settings = self
            .compaction_sampling_snapshot()
            .await
            .ok_or_else(|| crate::acp_error::compaction("Compaction settings unavailable"))?;
        // A refused compaction sends the model nothing first: no memory-save request (P123).
        let compacted = match self.compaction_refusal() {
            Some(refusal) => {
                tracing::warn!(session_id = %self.session_info.id, error = %refusal, "compaction refused");
                Err(crate::acp_error::compaction(refusal))
            }
            None => {
                self.maybe_pre_compaction_flush(total_tokens, &settings, "pre_compaction")
                    .await;
                self.run_compact_inner(
                    user_context,
                    None,
                    fuigo_telemetry::events::CompactionTrigger::Manual,
                    false,
                    &settings,
                    false,
                )
                .await
            }
        };
        if let Err(e) = compacted {
            let span = tracing::Span::current();
            span.record("success", false);
            span.record("error", crate::sampling::error::acp_error_text(&e).as_str());
            let kind = crate::session::helpers::session_compact::compact_error_kind(&e)
                .unwrap_or(crate::session::helpers::session_compact::CompactErrorKind::Failed);
            let detail =
                Self::user_facing_compact_error(&crate::sampling::error::acp_error_message(&e));
            let upstream = crate::sampling::error::upstream_from_acp(&e);
            return Err(crate::session::helpers::session_compact::with_upstream(
                e.data(crate::session::helpers::session_compact::compact_error_data(kind, &detail)),
                &upstream,
            ));
        }
        use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
        let tokens_after = self.chat_state_handle.get_total_tokens().await;
        let span = tracing::Span::current();
        span.record("post_tokens", tokens_after as i64);
        span.record("success", true);
        self.send_fuigo_notification(FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(total_tokens),
            tokens_after,
            elapsed_ms: None,
            summary_preview: None,
        })
        .await;
        self.emit_status_snapshot_detached();
        Ok(())
    }
    async fn emit_compact_cancelled(&self, auto_trigger: bool) -> Result<(), acp::Error> {
        if auto_trigger {
            use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
            self.send_fuigo_notification(FuigoSessionUpdate::AutoCompactCancelled {
                reason: crate::extensions::notification::AutoCompactCancelReason::UserCancelled,
            })
            .await;
        }
        Err(crate::session::helpers::session_compact::CompactFailure::cancelled_error())
    }
    /// The messages the model has not read cannot fit beside a summary and are never cut. Retrying cannot help until the
    /// window or the history changes, so this is the sticky size suppression: no further summary is paid for, and the
    /// notice promises no retry. It lifts when the settings change or the unread message text shrinks (a rewind that
    /// removes the oversized message, a turn whose answer read it): see [`Self::refresh_ineffective_compaction`].
    async fn abort_unseen_messages_do_not_fit(
        &self,
        tokens_before: u64,
        context_window: u64,
        key: &CompactionKey,
        conversation: &[ConversationItem],
    ) -> acp::Error {
        let detail = "the messages the model has not read yet do not fit beside the summary";
        let was_suppressed = self.compaction.is_suppressed();
        self.suppress_auto_compaction(SuppressReason::Size, detail, tokens_before, context_window)
            .await;
        if !was_suppressed && self.compaction.is_suppressed() {
            self.compaction
                .size_refused
                .replace(Some((key.clone(), unseen_message_floor(conversation))));
        }
        crate::acp_error::compaction(detail)
    }
    /// Suppress AUTO compaction after a deterministic failure.
    /// Scope depends on the reason (see [`SuppressReason::suppress_state`]).
    /// Emits telemetry and one notification per transition; manual `/compact` is exempt.
    /// Only `Other` shows `detail`; the canned reasons are already actionable.
    async fn suppress_auto_compaction(
        &self,
        reason: SuppressReason,
        detail: &str,
        estimated_tokens: u64,
        context_window: u64,
    ) {
        self.suppress_auto_compaction_with(
            reason,
            detail,
            &Default::default(),
            estimated_tokens,
            context_window,
        )
        .await;
    }
    /// [`Self::suppress_auto_compaction`] with what the provider said about the failure, so the notice fits it.
    async fn suppress_auto_compaction_with(
        &self,
        reason: SuppressReason,
        detail: &str,
        upstream: &fuigo_sampling_types::error::UpstreamError,
        estimated_tokens: u64,
        context_window: u64,
    ) {
        let new_state = reason.suppress_state();
        if self
            .compaction
            .auto_compact_suppressed
            .compare_exchange(
                SUPPRESS_NONE,
                new_state,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            )
            .is_ok()
        {
            tracing::warn!(
                suppress_reason = reason.as_str(),
                estimated_tokens,
                context_window,
                "auto-compaction suppressed after deterministic compaction failure"
            );
            fuigo_telemetry::session_ctx::log_event(
                fuigo_telemetry::events::AutoCompactSuppressed {
                    reason: reason.as_str(),
                    estimated_tokens,
                    context_window,
                },
            );
            self.send_fuigo_notification(
                crate::extensions::notification::SessionUpdate::AutoCompactFailed {
                    error: Self::suppress_notification_for(reason, detail, upstream),
                },
            )
            .await;
        }
    }
    /// Text for the suppression notification, canned per reason; `Other` carries the real error.
    /// Starts lowercase; the renderer prepends its own headline.
    #[cfg(test)]
    fn suppress_notification_message(reason: SuppressReason, detail: &str) -> String {
        Self::suppress_notification_for(reason, detail, &Default::default())
    }
    /// A usage limit that lifts with time is not a credit problem: say so, with the wait when the provider gave one.
    fn suppress_notification_for(
        reason: SuppressReason,
        detail: &str,
        upstream: &fuigo_sampling_types::error::UpstreamError,
    ) -> String {
        match reason {
            SuppressReason::CreditBlock if Self::is_time_limit(detail, upstream) => {
                let wait = upstream
                    .retry_after_s
                    .map(|s| format!(" Try again in about {}.", Self::wait_text(s)))
                    .unwrap_or_default();
                format!(
                    "you've reached a usage limit.{wait} Auto-compaction resumes once it lifts."
                )
            }
            SuppressReason::CreditBlock => {
                "out of credits or over your spending limit. Add credits and retry.".to_string()
            }
            SuppressReason::Auth => {
                "authentication problem — re-authenticate using /login and retry.".to_string()
            }
            SuppressReason::Size => "this conversation is too large to compact.".to_string(),
            SuppressReason::Schema => "this conversation can't be summarized.".to_string(),
            SuppressReason::Other => Self::failure_with_retry_guidance(detail),
        }
    }
    /// A limit that resets with time (an hourly cap, a 429) and not a spent balance.
    fn is_time_limit(detail: &str, upstream: &fuigo_sampling_types::error::UpstreamError) -> bool {
        let m = detail.to_ascii_lowercase();
        let balance = ["out of credits", "usage balance exhausted", "spending"]
            .iter()
            .any(|w| m.contains(w));
        let limit = upstream.http_status == Some(429)
            || upstream.retry_after_s.is_some()
            || m.contains("rate limit")
            || m.contains("usage limit");
        limit && !balance
    }
    fn wait_text(secs: u64) -> String {
        match secs {
            0..=119 => format!("{secs} seconds"),
            120..=7199 => format!("{} minutes", secs.div_ceil(60)),
            _ => format!("{} hours", (secs + 1800) / 3600),
        }
    }
    /// Retry/new-session guidance headline, normalized detail on its own line.
    /// Shared by the `Other` suppress arm and the transient failure; both retry on the next turn.
    fn failure_with_retry_guidance(detail: &str) -> String {
        const RETRY_GUIDANCE: &str =
            "it'll retry on the next turn, or start a new session using /new.";
        let detail = Self::user_facing_compact_error(detail);
        if detail.is_empty() {
            RETRY_GUIDANCE.to_string()
        } else {
            format!("{RETRY_GUIDANCE}\n{detail}")
        }
    }
    /// Map a deterministic failure's error text to a fixed, content-free [`SuppressReason`] (drives telemetry and the sticky-vs-per-turn scope).
    fn classify_suppress_reason(error_msg: &str) -> SuppressReason {
        let m = error_msg.to_ascii_lowercase();
        if m.contains("spending-limit")
            || m.contains("spending limit")
            || m.contains("out of credits")
            || m.contains("usage balance exhausted")
            || m.contains("usage limit reached")
        {
            SuppressReason::CreditBlock
        } else if is_context_length_error(&m) {
            SuppressReason::Size
        } else if m.contains("status 401") || m.contains("unauthorized") {
            SuppressReason::Auth
        } else if m.contains("invalid_request_error") {
            SuppressReason::Schema
        } else {
            SuppressReason::Other
        }
    }
    /// Strip the known internal prefixes (wrappers nest), then apply the shared normalize sequence ([`normalize_compact_detail`]).
    fn user_facing_compact_error(raw: &str) -> String {
        use crate::session::helpers::session_compact::normalize_compact_detail;
        const INTERNAL_PREFIXES: &[&str] = &[
            COMPACT_FAILED_PREFIX,
            COMPACTION_FAILED_GUARD_PREFIX,
            fuigo_compaction::sampler::SAMPLER_BUILD_FAILED_PREFIX,
            fuigo_compaction::sampler::SAMPLER_START_FAILED_PREFIX,
        ];
        let mut rest = raw.trim();
        loop {
            let Some(prefix) = INTERNAL_PREFIXES.iter().find(|p| {
                rest.as_bytes()
                    .get(..p.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(p.as_bytes()))
            }) else {
                break;
            };
            rest = rest[prefix.len()..].trim_start();
        }
        normalize_compact_detail(rest)
    }
    /// True for an auth/401 compact failure; callers abort the turn for a reauth resubmit instead of sampling oversized.
    pub(crate) fn is_auth_compact_error(err: &acp::Error) -> bool {
        matches!(
            Self::classify_suppress_reason(&crate::sampling::error::acp_error_message(err)),
            SuppressReason::Auth
        )
    }
    /// Terminal auth compact failure: emit RetryState auth (reauth stash) and auth_required.
    /// Separate from `AutoCompactFailed` (user-facing); this aborts the turn.
    pub(crate) async fn surface_compact_auth_failure(&self, err: acp::Error) -> acp::Error {
        use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
        use crate::extensions::notification::UNAUTHORIZED_NEEDLE;
        let mut upstream = crate::sampling::error::upstream_from_acp(&err);
        upstream.http_status = upstream.http_status.or(Some(401));
        let detailed = crate::sampling::error::acp_error_message(&err);
        let message = if detailed.to_ascii_lowercase().contains("unauthorized") {
            detailed
        } else {
            format!(
                "{UNAUTHORIZED_NEEDLE}: compaction failed — re-authenticate with /login \
                 and retry. ({detailed})"
            )
        };
        tracing::warn!(
            session_id = %self.session_info.id.0,
            error = %message,
            "auto-compact auth failure: aborting turn for re-auth"
        );
        fuigo_telemetry::unified_log::warn(
            "auto-compact auth failure: aborting turn for re-auth",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "message": fuigo_telemetry::sent_credentials::truncate_chars(&message, 300).0,
            })),
        );
        self.send_fuigo_notification(FuigoSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Failed {
                error_type: "auth".to_string(),
                message: message.clone(),
                upstream: upstream.clone(),
                verdicts: None,
            },
        ))
        .await;
        let mut data = crate::sampling::error::terminal_error_data(
            message,
            Some(401),
            fuigo_sampler::SamplingErrorKind::Auth,
        );
        crate::sampling::error::add_upstream_data(&mut data, &upstream);
        acp::Error::auth_required().data(crate::acp_error::typed_error_data(Some(data), "auth"))
    }
    /// Clear [`SUPPRESS_AUTH`] on login/token refresh (credit suppress waits for a 200).
    pub(crate) fn clear_auth_compact_suppression(&self) {
        let _ = self.compaction.auto_compact_suppressed.compare_exchange(
            SUPPRESS_AUTH,
            SUPPRESS_NONE,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    fn clear_sticky_compaction_suppression(&self) {
        self.compaction.ineffective.take();
        self.compaction.size_refused.take();
        let _ = self.compaction.auto_compact_suppressed.compare_exchange(
            SUPPRESS_STICKY,
            SUPPRESS_NONE,
            Relaxed,
            Relaxed,
        );
    }

    fn validate_compaction(&self, settings: &CompactionSettings, before: u64, after: u64) {
        if self.compaction_settings_changed(settings) {
            return;
        }
        let key = &settings.key;
        let compaction = &self.compaction;
        let ineffective = after >= before
            || fuigo_token_estimation::exceeds_threshold(after, key.window, key.threshold);
        if ineffective
            && compaction
                .auto_compact_suppressed
                .compare_exchange(SUPPRESS_NONE, SUPPRESS_STICKY, Relaxed, Relaxed)
                .is_ok()
        {
            compaction.ineffective.replace(Some((key.clone(), after)));
        }
    }

    /// The request's bytes (see [`fuigo_chat_state::estimate_text_request_bytes`]) and the model's size limit, when the
    /// request passes the auto-compaction threshold of that limit. `None` when the model sets no `max_request_bytes`:
    /// a protocol's built-in default is applied by the sampler only and is not a limit anyone chose, so it never triggers.
    async fn request_bytes_over_threshold(
        &self,
        settings: &CompactionSettings,
    ) -> Option<(u64, u64)> {
        let cap = settings.sampling.max_request_bytes?.get();
        let conversation = self.chat_state_handle.get_conversation_for_model().await;
        let tools = self.side_call_tool_specs().await;
        let bytes = fuigo_chat_state::estimate_text_request_bytes(&conversation, &tools);
        fuigo_token_estimation::exceeds_threshold(bytes, cap, settings.key.threshold)
            .then_some((bytes, cap))
    }

    /// [`Self::check_compaction_pressure`], then the same percentage applied to the model's request size limit.
    /// Where the last compaction left the request over it, the next one waits until the request has grown by a tenth of
    /// that threshold: what cannot be shrunk is not paid for on every prompt.
    pub(super) async fn check_compaction_trigger(
        &self,
        settings: CompactionSettings,
        estimated: u64,
    ) -> Option<AutoCompactAttempt> {
        let by_bytes = settings.clone();
        if let Some(attempt) = self.check_compaction_pressure(settings, estimated) {
            return Some(attempt);
        }
        if self.compaction.is_suppressed() || self.memory.is_flushing.load(Relaxed) {
            return None;
        }
        let Some((bytes, cap)) = self.request_bytes_over_threshold(&by_bytes).await else {
            self.compaction.size_floor.take();
            return None;
        };
        let step = cap.saturating_mul(u64::from(by_bytes.key.threshold)) / 1000;
        if self
            .compaction
            .size_floor
            .borrow()
            .as_ref()
            .is_some_and(|(key, left)| key == &by_bytes.key && bytes < left.saturating_add(step))
        {
            return None;
        }
        tracing::info!(model = %by_bytes.key.model, bytes, cap, "Pre-sampling auto-compaction triggered by request size");
        let mut attempt = by_bytes.attempt(bytes / fuigo_token_estimation::BYTES_PER_TOKEN);
        attempt.trigger.percentage = fuigo_token_estimation::usage_percentage_u8(bytes, cap);
        Some(attempt)
    }

    /// Records what a compaction left, for [`Self::check_compaction_trigger`], and says so when the request first stays
    /// over the size threshold.
    async fn note_size_after_compaction(&self, settings: &CompactionSettings) {
        let left = self.request_bytes_over_threshold(settings).await;
        let before = self
            .compaction
            .size_floor
            .replace(left.map(|(bytes, _)| (settings.key.clone(), bytes)));
        if let (None, Some((bytes, cap))) = (before, left) {
            tracing::warn!(
                bytes,
                cap,
                "request size still over the threshold after compaction"
            );
            let message = format!(
                "The conversation still takes about {bytes} of the {cap} bytes this model accepts per request after \
                 compaction. It is compacted again once it has grown further; the server may refuse large requests."
            );
            self.send_fuigo_notification(
                crate::extensions::notification::SessionUpdate::ConfigNotice { message },
            )
            .await;
        }
    }

    async fn refresh_ineffective_compaction(&self, settings: &CompactionSettings) {
        let size_refused = self.compaction.size_refused.borrow().clone();
        if let Some((key, floor)) = size_refused {
            let conversation = self.chat_state_handle.get_conversation().await;
            if key != settings.key || unseen_message_floor(&conversation) < floor {
                self.clear_sticky_compaction_suppression();
            }
        }
        let ineffective = &self.compaction.ineffective;
        if ineffective.borrow().is_some() {
            let conversation = self.chat_state_handle.get_conversation_for_model().await;
            let estimated = fuigo_chat_state::estimate_request_tokens(&conversation, &[]);
            if ineffective
                .borrow()
                .as_ref()
                .is_some_and(|(key, size)| key != &settings.key || estimated > *size)
            {
                self.clear_sticky_compaction_suppression();
            }
        }
    }

    /// Choose the post-compaction history for a forked session.
    /// Re-pin the inherited prefix, or release it when re-pinning would leave the fork at/over the auto-compact threshold.
    /// A release falls back to the self-contained summary the summarizer already built from the whole conversation.
    /// The release is recorded on the `run_compact_inner` span.
    ///
    /// This runtime release compensates for a verbatim mirror-fork that pinned its whole parent transcript.
    fn resolve_forked_compacted_history(
        &self,
        full_conv: &[ConversationItem],
        compacted_history: Vec<ConversationItem>,
        prefix_len: usize,
        tokens_before: u64,
        settings: &CompactionSettings,
        pending_exchange: &[ConversationItem],
        child_files: Option<Vec<(String, String)>>,
    ) -> (Vec<ConversationItem>, bool) {
        let compacted_len = compacted_history.len();
        let release_candidate = compacted_history.clone();
        match preserve_inherited_prefix(
            full_conv,
            compacted_history,
            prefix_len,
            child_files.as_deref(),
        ) {
            Ok(preserved) => {
                let projected_preserved =
                    project_preserved_reseed_tokens(
                        fuigo_chat_state::estimate_conversation_tokens(&preserved),
                        tokens_before,
                        fuigo_chat_state::estimate_conversation_tokens(full_conv),
                    ) + fuigo_chat_state::estimate_request_tokens(pending_exchange, &[]);
                if fuigo_token_estimation::exceeds_threshold(
                    projected_preserved,
                    settings.key.window,
                    settings.key.threshold,
                ) {
                    tracing::Span::current().record("compaction_prefix_released", true);
                    tracing::info!(
                        session_id = %self.session_info.id.0,
                        prefix_len,
                        projected_preserved,
                        "compaction: releasing inherited prefix under pressure"
                    );
                    (release_candidate, true)
                } else {
                    tracing::info!(
                        session_id = %self.session_info.id.0,
                        prefix_len,
                        compacted_len,
                        "Preserving inherited prefix across compaction"
                    );
                    (preserved, false)
                }
            }
            Err(original) => {
                tracing::warn!(
                    session_id = %self.session_info.id.0,
                    prefix_len,
                    conversation_len = full_conv.len(),
                    "Inherited prefix invalid, using compacted history as-is"
                );
                (original, true)
            }
        }
    }
    /// Inner implementation of compaction that supports an optional `auto_continue` payload for the checkpoint.
    #[tracing::instrument(
        name = "session.compact_inner",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            compaction_tokens_before = tracing::field::Empty,
            compaction_tokens_after = tracing::field::Empty,
            compaction_summary_chars = tracing::field::Empty,
            compaction_degenerate_rejections = tracing::field::Empty,
            compaction_input_overflow_rejections = tracing::field::Empty,
            compaction_deterministic_rejections = tracing::field::Empty,
            compaction_transient_rejections = tracing::field::Empty,
            compaction_attempts = tracing::field::Empty,
            compaction_trigger = tracing::field::Empty,
            compaction_trigger_pct = tracing::field::Empty,
            compaction_threshold_pct = tracing::field::Empty,
            compaction_outcome = tracing::field::Empty,
            compaction_stop_reason = tracing::field::Empty,
            compaction_ttft_ms = tracing::field::Empty,
            compaction_stream_ms = tracing::field::Empty,
            compaction_delta_count = tracing::field::Empty,
            compaction_itl_max_ms = tracing::field::Empty,
            compaction_two_pass_used = tracing::field::Empty,
            compaction_prefire_hit = tracing::field::Empty,
            compaction_pass2_latency_ms = tracing::field::Empty,
            compaction_prefire_waited_ms = tracing::field::Empty,
            compaction_prefire_stale = tracing::field::Empty,
            compaction_prefix_released = tracing::field::Empty,
        )
    )]
    async fn run_compact_inner(
        &self,
        user_context: Option<String>,
        auto_continue: Option<crate::extensions::notification::AutoContinueInfo>,
        trigger: fuigo_telemetry::events::CompactionTrigger,
        lossy_input: bool,
        settings: &CompactionSettings,
        idle: bool,
    ) -> Result<(), acp::Error> {
        // A compaction's rewrite of chat_history.jsonl is not acknowledged. While a load-time repair still owes its
        // backup that rewrite is refused, and memory and the checkpoint would move on while the file did not (P96).
        // Refuse before any request is made or anything changes.
        if let Some(error) = crate::session::storage::jsonl::load_repair::history_rewrite_refusal(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
            "compact the conversation",
        ) {
            tracing::warn!(session_id = %self.session_info.id, %error, "compaction refused");
            return Err(crate::acp_error::compaction(error));
        }
        let switch = settings.switch.as_ref();
        let switching = switch.is_some();
        let (cancel, _cancel_scope) = self.compaction.cancel.enter();
        // An idle apply runs on its attempt's own token: it stays cancelled even when a waiter abandoned the shared scope.
        let cancel = match idle.then(|| self.idle_attempt_token()).flatten() {
            Some(token) => token,
            None => switch.map_or(cancel, |switch| switch.control.cancel.clone()),
        };
        let tokens_before = self.chat_state_handle.get_total_tokens().await;
        tracing::Span::current().record("compaction_tokens_before", tokens_before as i64);
        // An idle attempt counts only once its commit landed: the auto path records it after Ok.
        if !idle && !switching {
            self.signals_handle().record_compaction(tokens_before);
        }
        let trigger_str = match trigger {
            fuigo_telemetry::events::CompactionTrigger::Manual => "manual",
            fuigo_telemetry::events::CompactionTrigger::Auto => "auto",
        };
        let context_window = settings.key.window;
        {
            let span = tracing::Span::current();
            let trigger_pct =
                ((tokens_before as f64 / context_window as f64) * 100.0).round() as i64;
            span.record("compaction_trigger_pct", trigger_pct);
            span.record("compaction_threshold_pct", settings.key.threshold as i64);
            span.record("compaction_trigger", trigger_str);
        }
        let summary_strips_reasoning = settings.sampling.api_backend == ApiBackend::Messages;
        let model_id = settings.key.model.clone();
        let compaction = fuigo_telemetry::events::CompactionScope::begin(
            fuigo_telemetry::events::CompactionBeginParams {
                trigger,
                tokens_used: tokens_before,
                context_window,
                model_id: model_id.clone(),
                user_context_provided: user_context.is_some(),
                compaction_mode: match self.compaction.compaction_mode {
                    fuigo_chat_state::CompactionMode::Summary => {
                        fuigo_telemetry::events::CompactionModeLabel::Summary
                    }
                    fuigo_chat_state::CompactionMode::Transcript => {
                        fuigo_telemetry::events::CompactionModeLabel::Transcript
                    }
                    fuigo_chat_state::CompactionMode::Segments(_) => {
                        fuigo_telemetry::events::CompactionModeLabel::Segments
                    }
                },
                two_pass_enabled: self.two_pass_active(),
                is_subagent: self.startup_hints.is_subagent,
            },
        );
        let compact_source = trigger_str;
        // Upstream PreCompact control: a hook may block this compaction or add instructions for the summary.
        let (decision, hook_instructions) = self
            .dispatch_pre_compact_hook(fuigo_hooks::event::HookPayload::PreCompact {
                source: compact_source.into(),
                trigger: compact_source.into(),
                custom_instructions: user_context.clone(),
            })
            .await;
        if let fuigo_hooks::result::PromptDecision::Block { reason, hook_name } = decision {
            let detail = format!("compaction blocked by PreCompact hook '{hook_name}': {reason}");
            tracing::info!(session_id = %self.session_info.id, %detail, "compaction blocked by hook");
            // An automatic compaction is skipped until the next turn, so a blocked overflow check does not loop on it.
            if !switching && matches!(trigger, fuigo_telemetry::events::CompactionTrigger::Auto) {
                self.suppress_auto_compaction(
                    SuppressReason::Other,
                    &detail,
                    tokens_before,
                    context_window,
                )
                .await;
            }
            return Err(crate::acp_error::compaction(detail));
        }
        let hook_instructions = hook_instructions
            .into_iter()
            .map(|context| context.text)
            .reduce(|all, text| format!("{all}\n\n{text}"));
        // The summarizer is pinned to the active goal; a `/compact <text>` focus the user typed still leads, then hooks'
        let user_context = crate::session::acp_session::merge_compaction_user_context(
            crate::session::acp_session::merge_compaction_user_context(
                user_context,
                hook_instructions,
            ),
            self.goal_compaction_user_context(),
        );
        let retry_delay_secs = 3u64;
        // The sampler's credential preflight can update chat state before the attempt starts.
        let (sampling_config, sampling_client) = self
            .compaction_sampler_for(settings, CallRole::Main, idle)
            .await?;
        let (compaction_epoch, prompt_index_at_compaction, full_conversation) = self
            .chat_state_handle
            .compaction_snapshot()
            .await
            .map_err(|e| crate::acp_error::compaction(e.to_string()))?;
        if self.compaction_settings_changed(settings) {
            return Err(crate::acp_error::compaction(
                "Compaction settings changed before sampling",
            ));
        }
        let conv_len = full_conversation.len();
        let system_message = full_conversation.iter().find_map(|item| match item {
            ConversationItem::System(_) => Some(item.clone()),
            _ => None,
        });
        let input_conversation = full_conversation.clone();
        let assembly_start = std::time::Instant::now();
        let segment_messages = if self.compaction.compaction_mode.writes_segments() {
            fuigo_chat_state::compaction_utils::prepare_conversation_for_segment(
                full_conversation.clone(),
            )
        } else {
            Vec::new()
        };
        const HISTORY_LEFT_OUT_NOTE: &str = "\n\nSome earlier user messages were too large for this summary and are missing from it, in whole or in part.";
        const UNANSWERED_LEFT_OUT_NOTE: &str = "\n\nAn earlier user message was too large, never got an answer and is missing from this summary, in whole or in part. \
If the user refers to it, say that you have not read all of it and ask for it in smaller parts.";
        const SUMMARY_BUDGET_RESERVE_TOKENS: u64 = 32_768;
        let verbatim_input_enabled = self.compaction.verbatim_input && !lossy_input;
        let mut simplified_messages = if verbatim_input_enabled {
            fuigo_chat_state::compaction_utils::prepare_conversation_for_verbatim_summarization(
                full_conversation,
                summary_strips_reasoning,
            )
        } else {
            fuigo_chat_state::compaction_utils::prepare_conversation_for_summarization(
                full_conversation,
            )
        };
        let pre_compaction_ms = assembly_start.elapsed().as_millis() as u64;
        if conv_len == 0 {
            tracing::error!(
                session_id = %self.session_info.id.0,
                "Compaction failed: conversation is empty (ChatStateActor may have died)"
            );
            return Err(crate::acp_error::compaction(format!(
                "{COMPACTION_FAILED_GUARD_PREFIX}conversation is empty"
            )));
        }
        let system_message = match system_message {
            Some(msg) => msg,
            None => {
                tracing::error!(
                    session_id = %self.session_info.id.0,
                    conversation_len = conv_len,
                    "Compaction failed: no system message in conversation history"
                );
                return Err(crate::acp_error::compaction(format!(
                    "{COMPACTION_FAILED_GUARD_PREFIX}no system message in conversation history"
                )));
            }
        };
        if simplified_messages.is_empty() {
            tracing::error!(
                session_id = %self.session_info.id.0,
                conversation_len = conv_len,
                "Compaction failed: simplified conversation is empty"
            );
            return Err(crate::acp_error::compaction(format!(
                "{COMPACTION_FAILED_GUARD_PREFIX}simplified conversation is empty"
            )));
        }
        if !simplified_messages
            .iter()
            .any(|msg| matches!(msg, ConversationItem::System(_)))
        {
            tracing::error!(
                session_id = %self.session_info.id.0,
                conversation_len = conv_len,
                simplified_len = simplified_messages.len(),
                "Compaction failed: no system message in simplified conversation"
            );
            return Err(crate::acp_error::compaction(format!(
                "{COMPACTION_FAILED_GUARD_PREFIX}no system message in simplified conversation"
            )));
        }
        // The summarization request replays the conversation, so it also replays the tool list the main turn last sent: same cached prefix
        let compaction_tools = if switching {
            vec![]
        } else {
            self.side_call_tool_specs().await
        };
        let compaction_tool_tokens =
            fuigo_chat_state::estimate_tool_specs_tokens(&compaction_tools);
        let compaction_hosted_tools = if switching {
            vec![]
        } else {
            self.hosted_tools_for_turn()
        };
        let prompt = build_compaction_prompt(user_context.as_deref(), false);
        let prompt_tokens = fuigo_token_estimation::estimate_tokens(&prompt);
        let input_limit = settings.summary_limit;
        let flux_trims = settings.flux_trims;
        let room = input_limit.saturating_sub(prompt_tokens + compaction_tool_tokens);
        // The fit does not see the images inside tool results; the lossy rung has none.
        let result_images = fuigo_chat_state::estimate_request_tokens(&input_conversation, &[])
            - fuigo_chat_state::estimate_conversation_tokens(&input_conversation);
        let fitted_budget = context_window
            .saturating_sub(SUMMARY_BUDGET_RESERVE_TOKENS.min(context_window / 4))
            .saturating_sub(compaction_tool_tokens)
            .min(room.saturating_sub(result_images));
        let lossy_budget = lossy_input_budget(context_window, compaction_tool_tokens).min(room);
        let over_limit = |items: &[ConversationItem]| {
            over_summary_limit(items, prompt_tokens, &compaction_tools, input_limit)
        };
        if lossy_input || (!verbatim_input_enabled && over_limit(&simplified_messages)) {
            simplified_messages = fuigo_chat_state::compaction_utils::fit_conversation_to_budget(
                simplified_messages,
                lossy_budget,
            );
        }
        tracing::info!(
            num_tools = compaction_tools.len(),
            tool_tokens = compaction_tool_tokens,
            "Running compact with model '{}' (user model: '{}')",
            &sampling_config.model,
            &sampling_config.model
        );
        let mut last_error: Option<acp::Error> = None;
        let mut last_failure_outcome = CompactionOutcome::Failed;
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum InputStage {
            Verbatim,
            VerbatimFitted,
            Lossy,
        }
        impl InputStage {
            fn as_str(self) -> &'static str {
                match self {
                    Self::Verbatim => "verbatim",
                    Self::VerbatimFitted => "verbatim_fitted",
                    Self::Lossy => "lossy",
                }
            }
        }
        let mut input_stage = if verbatim_input_enabled {
            InputStage::Verbatim
        } else {
            InputStage::Lossy
        };
        let use_short_prompt = false;
        let started_at = chrono::Utc::now().to_rfc3339();
        let estimated_input_tokens =
            fuigo_chat_state::estimate_conversation_tokens(&simplified_messages);
        let auto_trigger = matches!(trigger, fuigo_telemetry::events::CompactionTrigger::Auto);
        let wall_clock_budget_secs = self
            .agent
            .borrow()
            .compaction_policy()
            .wall_clock_budget_secs;
        let mut sampler =
            crate::session::helpers::full_replace_compaction::ShellCompactionSampler::new(
                use_short_prompt,
                user_context.clone(),
                compaction_tools.clone(),
                compaction_hosted_tools.clone(),
                compaction_tool_tokens,
                sampling_client,
                self.summary_usage_recorder(settings),
                self.session_info.id.clone(),
                sampling_config.clone(),
                self.inference_idle_timeout,
                wall_clock_budget_secs,
                self.compaction.tool_choice,
                cancel.clone(),
            );
        sampler.switch = switch.map(|switch| switch.control.clone());
        if switching && StepSends::summary_room() == 0 {
            return Err(crate::acp_error::compaction(
                "No model request remains for the history summary.",
            ));
        }
        let observer =
            crate::session::helpers::full_replace_compaction::ShellFullReplaceObserver::new(
                trigger,
                context_window,
                compaction.compaction_id.clone(),
                self.session_info.id.0.to_string(),
                estimated_input_tokens,
                retry_delay_secs,
            );
        if auto_trigger {
            // Message text is never cut, so when the least the fitter can shorten the tail to (that text, a marker per
            // tool result, a notice per image) cannot fit, nothing is paid for.
            let carried = fuigo_chat_state::compaction_utils::extract_last_real_user_query(
                &input_conversation,
            );
            let tail = fuigo_chat_state::compaction_utils::unseen_tail(
                &input_conversation,
                lossy_input,
                carried.as_deref(),
            );
            let floor = if fuigo_chat_state::compaction_utils::has_unseen_message(&tail) {
                fuigo_chat_state::compaction_utils::unseen_tail_min_tokens(&tail)
            } else {
                0
            };
            // The same room as the fit after the summary, with the one part of the head known now: the system message.
            let room = unseen_tail_room(
                settings,
                std::slice::from_ref(&system_message),
                compaction_tool_tokens,
            );
            if floor > room {
                if switching {
                    return Err(crate::acp_error::compaction(
                        "The latest messages do not fit the target model.",
                    ));
                }
                return Err(self
                    .abort_unseen_messages_do_not_fit(
                        tokens_before,
                        context_window,
                        &settings.key,
                        &input_conversation,
                    )
                    .await);
            }
        }
        let mut request_turns = simplified_messages.clone();
        // A summary carries the same conversation plus its instructions, so the whole one would be refused as well.
        if settings.size_refused
            && let Some(turns) = fuigo_chat_state::compaction_utils::fit_below_refused(
                request_turns.clone(),
                &input_conversation,
            )
        {
            request_turns = turns;
        }
        let mut input_overflow_rejections: u32 = 0;
        let (two_pass_output, veto) = if switching {
            (None, false)
        } else {
            fuigo_sampler::with_retry_veto(Box::pin(self.try_two_pass_pass2_apply(
                user_context.as_deref(),
                summary_strips_reasoning,
                settings,
                idle,
            )))
            .await
        };
        if veto && two_pass_output.is_none() && !cancel.is_cancelled() {
            return Err(crate::acp_error::compaction(format!(
                "{COMPACT_FAILED_PREFIX}provider declined a retry"
            )));
        }
        let two_pass_used = two_pass_output.is_some();
        // Idle compaction budgets two samples: a missing pass-2 never falls into the single-pass summary.
        if idle && !two_pass_used {
            if cancel.is_cancelled() {
                return Err(
                    crate::session::helpers::session_compact::CompactFailure::cancelled_error(),
                );
            }
            if let Some(reason) = self.compaction.idle.skip.get() {
                return Err(crate::acp_error::compaction(format!(
                    "idle compaction stopped: {reason}"
                )));
            }
            return Err(crate::acp_error::compaction(format!(
                "{COMPACT_FAILED_PREFIX}the idle summary's second pass failed"
            )));
        }
        // The apply's own sampler preflight can refresh credentials: only a change from outside makes a failure stale.
        let credentials_revision = self.chat_state_handle.credentials_revision();
        let mut compact_summary: Option<String> =
            two_pass_output.as_ref().map(|o| o.content.clone());
        while compact_summary.is_none() {
            // The last rung always goes out: a session that can never be summarised is worse than a summary Flux cut.
            let over = over_limit(&request_turns);
            if !switching && over && flux_trims && !self.compaction.cut_notice.replace(true) {
                self.send_slash_command_output(
                    "The oldest part of this conversation is left out of its summary: above 85% of the window Flux \
                     drops older messages without saying so, so Fuigo sends at most 80%. If you raised \
                     `auto_compact_threshold_percent`, 75 or less keeps more.",
                )
                .await;
            }
            let kept_back = over && input_stage != InputStage::Lossy;
            let sampled = if kept_back {
                Err(fuigo_compaction::FullReplaceError::Sampler {
                    message: format!(
                        "{COMPACT_FAILED_PREFIX}over the limit of {input_limit} tokens"
                    ),
                    deterministic: true,
                    context_overflow: true,
                })
            } else {
                fuigo_compaction::sample_full_replace_summary(
                    &sampler,
                    &request_turns,
                    user_context.as_deref(),
                    &fuigo_compaction::FullReplaceConfig {
                        max_attempts: if switching {
                            1
                        } else {
                            SUMMARY_ATTEMPTS.min(StepSends::summary_room())
                        },
                        retry_delay_secs,
                        sampling_timeout_secs: 0,
                    },
                    &observer,
                )
                .await
            };
            if sampled.is_err()
                && (self.compaction_settings_changed(settings)
                    || self.chat_state_handle.credentials_revision() != credentials_revision)
            {
                return Err(crate::acp_error::compaction(
                    "Compaction settings changed during sampling",
                ));
            }
            match sampled {
                Ok(summary) => {
                    compact_summary = Some(summary.summary);
                    break;
                }
                Err(fuigo_compaction::FullReplaceError::NothingToCompact) => {
                    last_error = Some(crate::acp_error::compaction(format!(
                        "{COMPACT_FAILED_PREFIX}nothing to compact"
                    )));
                    break;
                }
                Err(fuigo_compaction::FullReplaceError::EmptyResponse) => {
                    last_failure_outcome = if observer.degenerate_seen() {
                        CompactionOutcome::Degenerate
                    } else {
                        CompactionOutcome::Transient
                    };
                    last_error = Some(crate::acp_error::compaction(
                        observer.last_error_message().unwrap_or_else(|| {
                            format!("{COMPACT_FAILED_PREFIX}model returned empty response")
                        }),
                    ));
                    break;
                }
                Err(fuigo_compaction::FullReplaceError::Sampler {
                    message,
                    deterministic,
                    context_overflow,
                }) => {
                    if cancel.is_cancelled()
                        || message.contains(
                            crate::session::helpers::session_compact::COMPACT_CANCELLED_MSG,
                        )
                    {
                        return self
                            .emit_compact_cancelled(auto_trigger && !idle && !switching)
                            .await;
                    }
                    if context_overflow {
                        if switching || StepSends::summary_room() == 0 {
                            last_failure_outcome = CompactionOutcome::Deterministic;
                            last_error = Some(crate::acp_error::compaction(message));
                            break;
                        }
                        let mut stage = input_stage;
                        let mut next = None;
                        while next.is_none() {
                            stage = match stage {
                                InputStage::Verbatim => InputStage::VerbatimFitted,
                                InputStage::VerbatimFitted => InputStage::Lossy,
                                InputStage::Lossy => break,
                            };
                            let conv = self.chat_state_handle.get_conversation().await;
                            let turns = match stage {
                                InputStage::VerbatimFitted => {
                                    let verbatim = fuigo_chat_state::compaction_utils::prepare_conversation_for_verbatim_summarization(
                                        conv,
                                        summary_strips_reasoning,
                                    );
                                    fuigo_chat_state::compaction_utils::fit_conversation_to_budget(
                                        verbatim,
                                        fitted_budget,
                                    )
                                }
                                InputStage::Lossy => {
                                    fuigo_chat_state::compaction_utils::fit_conversation_to_budget(
                                        fuigo_chat_state::compaction_utils::prepare_conversation_for_summarization(
                                            conv,
                                        ),
                                        lossy_budget,
                                    )
                                }
                                InputStage::Verbatim => {
                                    unreachable!("ladder only steps forward")
                                }
                            };
                            next = if kept_back {
                                Some(turns)
                            } else {
                                fuigo_chat_state::compaction_utils::fit_below_refused(
                                    turns,
                                    &request_turns,
                                )
                            };
                        }
                        if let Some(turns) = next {
                            input_overflow_rejections += 1;
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::CompactionRetryDegraded {
                                    trigger,
                                    reason: "input_overflow",
                                    from_stage: Some(input_stage.as_str()),
                                    to_stage: Some(stage.as_str()),
                                    summary_chars: None,
                                    attempt: observer.attempt_count(),
                                    context_window,
                                    compaction_id: compaction.compaction_id.clone(),
                                },
                            );
                            tracing::warn!(
                                session_id = %self.session_info.id.0,
                                ?stage,
                                error = %message,
                                "Compaction input overflowed deterministically; stepping down the input ladder to avoid an incompactable state"
                            );
                            request_turns = turns;
                            input_stage = stage;
                            continue;
                        }
                        last_failure_outcome = CompactionOutcome::Deterministic;
                        if auto_trigger {
                            self.suppress_auto_compaction(
                                SuppressReason::Size,
                                &message,
                                estimated_input_tokens,
                                context_window,
                            )
                            .await;
                        }
                        last_error = Some(crate::acp_error::compaction(message));
                        break;
                    }
                    if deterministic {
                        last_failure_outcome = CompactionOutcome::Deterministic;
                        if auto_trigger && !switching {
                            let reason = Self::classify_suppress_reason(&message);
                            self.suppress_auto_compaction_with(
                                reason,
                                &message,
                                &sampler.last_upstream(),
                                estimated_input_tokens,
                                context_window,
                            )
                            .await;
                        }
                        last_error = Some(crate::acp_error::compaction(message));
                        break;
                    }
                    last_failure_outcome = CompactionOutcome::Transient;
                    last_error = Some(crate::acp_error::compaction(message));
                    break;
                }
            }
        }
        let telemetry = observer.into_telemetry();
        let persist_request = |summary, error| {
            if !two_pass_used && let Some(history) = sampler.take_last_attempted_items() {
                self.persist_compaction_request_artifact(
                    history,
                    compaction_tools,
                    user_context.as_deref(),
                    use_short_prompt,
                    &sampling_config.model,
                    trigger,
                    summary,
                    error,
                    telemetry.attempts,
                    telemetry.attempt_details,
                    started_at,
                );
            }
        };
        let compact_output = match compact_summary {
            Some(_) => match two_pass_output {
                Some(tp) => tp,
                None => sampler
                    .take_last_success()
                    .expect("a successful full-replace sample stashes its CompactOutput"),
            },
            None => {
                let span = tracing::Span::current();
                span.record("compaction_attempts", telemetry.attempts as i64);
                span.record(
                    "compaction_degenerate_rejections",
                    telemetry.degenerate_rejections as i64,
                );
                span.record(
                    "compaction_input_overflow_rejections",
                    input_overflow_rejections as i64,
                );
                span.record(
                    "compaction_deterministic_rejections",
                    telemetry.deterministic_rejections as i64,
                );
                span.record(
                    "compaction_transient_rejections",
                    telemetry.transient_rejections as i64,
                );
                span.record("compaction_outcome", last_failure_outcome.as_str());
                persist_request(
                    telemetry.last_rejected_summary.as_deref(),
                    last_error.as_ref(),
                );
                return Err(crate::session::helpers::session_compact::with_upstream(
                    last_error.unwrap_or_else(|| {
                        crate::acp_error::compaction("compaction failed: unknown error")
                    }),
                    &sampler.last_upstream(),
                ));
            }
        };
        let generate_session_compact = compact_output.content.clone();
        let super::RenderedPrefix {
            text: user_message_prefix,
            marks: prefix_marks,
        } = self.build_user_message_prefix().await;
        let conversation = input_conversation;
        let (discovered_agents_md, all_skills_for_compaction, _edited_paths, mut state_context) =
            if use_short_prompt {
                let empty_edited: std::collections::BTreeSet<String> = Default::default();
                let ctx = CompactionStateContext::build(
                    &conversation,
                    CompactionInputs {
                        goal_objective: self.goal_objective_for_compaction(),
                        ..Default::default()
                    },
                )
                .await;
                (Vec::<std::path::PathBuf>::new(), vec![], empty_edited, ctx)
            } else {
                // Never hold `self.agent.borrow()` across `.await`: a zero-turn harness rebuild
                // (`/model` to an incompatible agent type) takes `borrow_mut` on the same
                // `RefCell`, and a `Ref` parked at a suspension point would make that panic.
                let bridge = self.tool_bridge_handle();
                let agents_md: Vec<std::path::PathBuf> = bridge
                    .agents_md_reminded_paths()
                    .await
                    .into_iter()
                    .collect();
                let skills = self.slash_skills_for_resolve().await;
                let edited_paths = self.chat_state_handle.get_agent_edited_paths().await;
                let ctx = {
                    let bridge_tasks = bridge.list_background_tasks().await;
                    let pending_tasks: Vec<_> =
                        bridge_tasks.into_iter().filter(|t| !t.completed).collect();
                    let (execute_tool_name, monitor_tool_name) = if pending_tasks.is_empty() {
                        (None, None)
                    } else {
                        self.tool_names_by_kind(
                            "${{ tools.by_kind.execute }}",
                            "${{ tools.by_kind.monitor }}",
                        )
                        .await
                    };
                    let running_tasks: Vec<_> = pending_tasks
                        .into_iter()
                        .map(|t| {
                            let tool_name = match t.kind {
                                fuigo_tools::computer::types::TaskKind::Monitor => {
                                    monitor_tool_name.clone()
                                }
                                fuigo_tools::computer::types::TaskKind::Bash => {
                                    execute_tool_name.clone()
                                }
                            };
                            CompactionStateContext::task_summary(
                                t.task_id, t.command, "running", tool_name,
                            )
                        })
                        .collect();
                    let running_subagents = if let Some(ref event_tx) =
                        self.tool_context.subagent_event_tx
                    {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        use fuigo_tools::implementations::fuigo_build::task::types::{
                            SubagentEvent, SubagentListActiveRequest,
                        };
                        let _ =
                            event_tx.send(SubagentEvent::ListActive(SubagentListActiveRequest {
                                parent_session_id: self.session_id_string(),
                                respond_to: tx,
                            }));
                        rx.await
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| crate::session::helpers::compaction_context::RunningSubagentSummary {
                            subagent_id: s.subagent_id,
                            subagent_type: s.subagent_type,
                            description: s.description,
                            elapsed_ms: s.elapsed_ms,
                        })
                        .collect()
                    } else {
                        vec![]
                    };
                    let connected_mcp_servers = {
                        use crate::session::helpers::compaction_context::CompactionServerSummary;
                        use fuigo_tools::implementations::search_tool::{
                            sanitize_description, truncate_description,
                        };
                        self.connected_server_summaries()
                            .into_iter()
                            .map(|s| {
                                let desc = s
                                    .description
                                    .map(|d| truncate_description(&sanitize_description(&d)))
                                    .filter(|d| !d.is_empty());
                                CompactionServerSummary {
                                    name: s.name,
                                    tool_count: s.tool_count,
                                    description: desc,
                                }
                            })
                            .collect()
                    };
                    let todos = {
                        use crate::session::helpers::compaction_context::{
                            TodoSummary, TodoSummaryStatus,
                        };
                        use crate::tools::todo::{TodoState, TodoStatus};
                        use fuigo_tools::types::resources::State;
                        let bridge = self.agent.borrow().tool_bridge().clone();
                        bridge
                            .read_resource::<State<TodoState>>()
                            .await
                            .map(|s| {
                                s.0.todo_items_with_ids()
                                    .map(|(id, item)| TodoSummary {
                                        id: id.clone(),
                                        content: item.content.clone(),
                                        status: match item.status {
                                            TodoStatus::Pending => TodoSummaryStatus::Pending,
                                            TodoStatus::InProgress => TodoSummaryStatus::InProgress,
                                            TodoStatus::Completed => TodoSummaryStatus::Completed,
                                            TodoStatus::Cancelled => TodoSummaryStatus::Cancelled,
                                        },
                                    })
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    let scheduled_loops = {
                        use crate::session::helpers::compaction_context::ScheduledLoopSummary;
                        let now = chrono::Utc::now();
                        let bridge = self.agent.borrow().tool_bridge().clone();
                        bridge
                            .list_scheduled_tasks()
                            .await
                            .into_iter()
                            .filter_map(|t| {
                                let next_fire_at =
                                    format_loop_next_fire(t.pending_fire_at(now)?, now);
                                Some(ScheduledLoopSummary {
                                    interval: t.human_schedule(),
                                    task_id: t.id,
                                    next_fire_at,
                                    prompt: t.prompt,
                                    recurring: t.recurring,
                                    durable: t.durable,
                                    foreground: t.foreground,
                                })
                            })
                            .collect()
                    };
                    let workflows = {
                        use crate::session::helpers::compaction_context::WorkflowRunSummary;
                        let tracker = self.workflow_tracker().await;
                        let guard = tracker.lock();
                        guard
                            .list()
                            .into_iter()
                            .filter(|r| !r.status.is_terminal())
                            .map(|r| WorkflowRunSummary {
                                elapsed_ms: guard.elapsed_ms(&r.run_id),
                                name: r.name,
                                run_id: r.run_id,
                                status: r.status.as_str().to_string(),
                                objective: r.objective,
                                current_phase: r.current_phase,
                                agents_used: r.agents_used,
                                agent_budget: r.agent_budget,
                            })
                            .collect::<Vec<_>>()
                    };
                    let workflow_tool_name = if workflows.is_empty() {
                        None
                    } else {
                        use fuigo_tools::types::tool::ToolKind;
                        self.tool_bridge_handle()
                            .tool_for_kind(ToolKind::Workflow)
                            .await
                            .filter(|s| !s.is_empty())
                    };
                    CompactionStateContext::build(
                        &conversation,
                        CompactionInputs {
                            running_tasks,
                            running_subagents,
                            agent_edited_paths: edited_paths.clone(),
                            connected_mcp_servers,
                            todos,
                            scheduled_loops,
                            workflows,
                            workflow_tool_name,
                            goal_objective: self.goal_objective_for_compaction(),
                            ..Default::default()
                        },
                    )
                    .await
                };
                (agents_md, skills, edited_paths, ctx)
            };
        // Upstream resets the image context for the Cursor harness. Fuigo compiles only the
        // constant-`false` twin of `is_cursor_harness`, so that harness never reaches here and the
        // guard is omitted rather than carried as dead code.
        let harvested_paths: Vec<String> = std::mem::take(&mut state_context.images.attached_paths);
        let (kept, dropped_paths) = if harvested_paths.is_empty() {
            (Vec::new(), 0)
        } else {
            match Ok::<_, std::io::Error>(crate::session::persistence::session_dir(
                &self.session_info,
            )) {
                // `<sessions_root>/<cwd-dir>/<session-id>`: any session's assets qualify, so a fork keeps the
                // images its inherited transcript names in the parent's `assets/`.
                Ok(session_dir) => match session_dir.parent().and_then(std::path::Path::parent) {
                    Some(sessions_root) => {
                        retain_session_asset_files(harvested_paths, sessions_root).await
                    }
                    None => (Vec::new(), harvested_paths.len()),
                },
                Err(error) => {
                    tracing::warn!(
                        ?error,
                        "compaction: session dir unavailable; attached image paths dropped"
                    );
                    (Vec::new(), harvested_paths.len())
                }
            }
        };
        state_context.images.attached_paths = kept;
        if dropped_paths > 0 {
            tracing::debug!(
                session_id = %self.session_info.id.0,
                dropped_paths,
                "compaction: dropped attached image paths that are not session asset files"
            );
        }
        use crate::session::helpers::compaction_context::SubagentToolNames;
        let subagent_tool_names: Option<SubagentToolNames> =
            if use_short_prompt || state_context.running_subagents.is_empty() {
                None
            } else {
                let (poll_name, cancel_name) = self
                    .tool_names_by_kind(
                        "${{ tools.by_kind.background_task_action }}",
                        "${{ tools.by_kind.kill_task_action }}",
                    )
                    .await;
                match (poll_name, cancel_name) {
                    (Some(poll), Some(cancel)) => Some(SubagentToolNames { poll, cancel }),
                    (poll, cancel) => {
                        tracing::warn!(
                            session_id = %self.session_info.id.0,
                            poll_resolved = poll.is_some(),
                            cancel_resolved = cancel.is_some(),
                            "could not resolve subagent tool names, \
                             omitting subagent reminder from compacted conversation"
                        );
                        None
                    }
                }
            };
        use crate::session::helpers::compaction_context::McpToolNames;
        let mcp_tool_names: Option<McpToolNames> =
            if use_short_prompt || state_context.connected_mcp_servers.is_empty() {
                None
            } else {
                let (search_name, call_name) = self
                    .tool_names_by_kind(
                        "${{ tools.by_kind.search_tool }}",
                        "${{ tools.by_kind.use_tool }}",
                    )
                    .await;
                match (search_name, call_name) {
                    (Some(search), Some(call)) => Some(McpToolNames { search, call }),
                    _ => None,
                }
            };
        let memory_backend_impl = {
            let g = self.memory.storage.borrow();
            g.as_ref()
                .zip(self.memory.backend_params.as_ref())
                .map(|(storage, params)| {
                    crate::session::memory::MemoryBackendImpl::from_session_params(
                        storage.clone(),
                        &crate::session::memory::MemoryBackendParams {
                            search_source:
                                crate::session::memory::MemorySearchSource::CompactionRecovery,
                            ..params.clone()
                        },
                    )
                })
        };
        let memory_opt_out = false;
        let memory_ref: Option<&dyn fuigo_tools::types::memory_backend::MemoryBackend> =
            if memory_opt_out {
                None
            } else {
                memory_backend_impl
                    .as_ref()
                    .map(|b| b as &dyn fuigo_tools::types::memory_backend::MemoryBackend)
            };
        let suppress_state_reminder = false;
        let workflow_listing = self.workflow_listing_for_prompt();
        let system_reminder = if suppress_state_reminder {
            workflow_listing.as_deref().map(|listing| {
                let tag = self.reminder_wrapper_tag();
                format!("<{tag}>\n## Available Workflows\n{listing}\n</{tag}>")
            })
        } else {
            to_system_reminder(
                &state_context,
                &discovered_agents_md,
                &all_skills_for_compaction,
                memory_ref,
                subagent_tool_names.as_ref(),
                mcp_tool_names.as_ref(),
                workflow_listing.as_deref(),
                self.memory.storage().as_ref(),
            )
            .await
        };
        let system_reminder = {
            let plan_path = {
                let guard = self.plan_mode.lock();
                guard
                    .is_active()
                    .then(|| guard.plan_file_path().to_path_buf())
            };
            if let Some(plan_path) = plan_path {
                let plan_has_content =
                    crate::session::plan_mode::plan_file_has_content(&plan_path).await;
                let template = crate::session::plan_mode::plan_mode_reminder_full_template();
                let wrapper = self.reminder_wrapper_tag();
                let rendered = self
                    .render_plan_template(template, &plan_path, plan_has_content)
                    .await;
                match (system_reminder, rendered) {
                    (Some(mut existing), Some(plan_section)) => {
                        if let Some(pos) = existing.rfind("</system-reminder>") {
                            existing.insert_str(pos, &format!("\n\n{}\n", plan_section));
                        } else {
                            existing.push_str("\n\n");
                            existing.push_str(&plan_section);
                        }
                        Some(existing)
                    }
                    (None, Some(plan_section)) => Some(format!(
                        "<{tag}>\n{body}\n</{tag}>",
                        tag = wrapper,
                        body = plan_section,
                    )),
                    (existing, None) => {
                        tracing::warn!(
                            session_id = %self.session_info.id.0,
                            "compaction: plan mode active but template render failed"
                        );
                        existing
                    }
                }
            } else {
                system_reminder
            }
        };
        let system_reminder = if let Some(goal_section) = self.compaction_goal_section().await {
            use crate::session::acp_session::splice_goal_section;
            match system_reminder {
                Some(existing) => Some(splice_goal_section(&existing, &goal_section)),
                None => {
                    let tag = self.reminder_wrapper_tag();
                    Some(format!("<{tag}>\n{goal_section}\n</{tag}>"))
                }
            }
        } else {
            system_reminder
        };
        if let Some(ref recovery_backend) = memory_backend_impl {
            let n = recovery_backend
                .search_counter
                .load(std::sync::atomic::Ordering::Relaxed);
            if n > 0 {
                self.memory
                    .compaction_recovery_count
                    .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                tracing::debug!(
                    target: fuigo_telemetry::memory_log::TARGET,
                    count = n,
                    "MEMORY_COMPACTION_RECOVERY: {} search(es) performed",
                    n,
                );
            }
        }
        let agents_md_reminder = self.agent.borrow().agents_md_user_reminder();
        let mut compaction_context = state_context.for_compaction();
        let prefix_len = if self
            .compaction
            .prefix_released
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0
        } else {
            self.startup_hints.inherited_prefix_len.unwrap_or(0)
        };
        let unseen = match conversation.get(prefix_len..) {
            Some(local_history)
                if matches!(trigger, fuigo_telemetry::events::CompactionTrigger::Auto) =>
            {
                fuigo_chat_state::compaction_utils::split_unseen_tail(
                    local_history,
                    lossy_input,
                    compaction_context.last_user_query.as_deref(),
                    system_reminder.as_deref(),
                )
            }
            _ => Default::default(),
        };
        // An item the tail keeps in place is not carried a second time ahead of the summary.
        if unseen.query_in_tail {
            compaction_context.last_user_query = None;
        }
        if unseen.anchor_in_tail {
            compaction_context.agent_message_anchor = None;
        }
        let compaction_state_context: &CompactionStateContext = &compaction_context;
        tracing::debug!(
            session_id = %self.session_info.id.0,
            has_last_user_query = compaction_state_context.last_user_query.is_some(),
            last_turn_image_parts = compaction_state_context.images.last_turn_image_parts.len(),
            has_last_turn_image_files = compaction_state_context
                .images
                .last_turn_image_files
                .is_some(),
            "compaction: last-turn image context"
        );
        let staged_left_out = switch.map(|_| self.compaction.left_out.clone());
        let left_out = staged_left_out
            .as_ref()
            .unwrap_or(&self.compaction.left_out);
        if !compaction_state_context
            .images
            .last_turn_image_parts
            .is_empty()
        {
            // The smaller request tries the question's images again.
            left_out.borrow_mut().remove("questionImages");
        }
        let mut transcript_hint = self.transcript_hint();
        if !two_pass_used {
            let (any, unanswered) = fuigo_chat_state::compaction_utils::messages_left_out(
                &conversation,
                &request_turns,
                &unseen.items,
            );
            if any {
                let mut left_out = left_out.borrow_mut();
                left_out.insert("history");
                let note = if unanswered {
                    left_out.insert("unansweredMessage");
                    UNANSWERED_LEFT_OUT_NOTE
                } else {
                    HISTORY_LEFT_OUT_NOTE
                };
                transcript_hint.get_or_insert_default().push_str(note);
            }
        }
        let summary_count = self
            .compaction
            .count
            .load(std::sync::atomic::Ordering::Relaxed);
        let apply_start = std::time::Instant::now();
        let raw_compacted = build_compacted_history(CompactedHistoryInput {
            system_message,
            user_message_prefix,
            agents_md_reminder,
            state_context: compaction_state_context,
            compaction_summary: generate_session_compact.clone(),
            system_reminder,
            summary_before_recent: use_short_prompt,
            transcript_hint,
            summary_count,
        });
        let sanitize_result = sanitize_compacted_history(raw_compacted);
        let compacted_history = if sanitize_result.stripped_tool_call_ids.is_empty() {
            sanitize_result.items
        } else {
            tracing::warn!(
                session_id = %self.session_info.id,
                stripped_count = sanitize_result.stripped_tool_call_ids.len(),
                stripped_ids = ?sanitize_result.stripped_tool_call_ids,
                "compaction: stripped orphaned ToolResults from compacted history"
            );
            sanitize_result.items
        };
        // The head holds no tool call or result (`for_compaction` keeps only state markers of the working tail), and the
        // retained tail is repaired on its own (`split_unseen_tail`), so the sanitized head is already valid.
        let mut compacted_history = compacted_history;
        let pending_exchange = unseen.items;
        let mut withheld = false;
        if let Some(prefix) = compacted_history
            .iter_mut()
            .find(|item| matches!(item, ConversationItem::User(_)))
        {
            if !self.instructions_built_trusted.get() {
                prefix.mark_project_files_withheld();
                withheld = true;
            } else if !prefix_marks.is_empty()
                && let ConversationItem::User(user) = prefix
            {
                // The prefix was rendered from the trusted list just above: record where its files sit.
                user.instruction_provenance = Some(
                    fuigo_sampling_types::InstructionProvenance::HarnessPrefix(prefix_marks),
                );
            }
        }
        let post_compaction_ms = apply_start.elapsed().as_millis() as u64;
        let original_user_info = self
            .chat_state_handle
            .get_conversation_item_at(1)
            .await
            // A peer state marker can sit at this index after a compaction; it is never the user's text.
            .filter(|item| !item.is_peer_influence_marker())
            .and_then(|item| match item {
                ConversationItem::User(parts) => {
                    parts.content.into_iter().next().and_then(|p| match p {
                        fuigo_sampling_types::ContentPart::Text { text } => {
                            Some(text.as_ref().to_owned())
                        }
                        _ => None,
                    })
                }
                _ => None,
            });
        if cancel.is_cancelled() {
            return self
                .emit_compact_cancelled(auto_trigger && !idle && !switching)
                .await;
        }
        let release_minted = switching
            && conversation.get(..prefix_len).is_some_and(|prefix| {
                prefix
                    .iter()
                    .any(crate::session::acp_session::is_model_minted)
            });
        let (mut compacted_history, prefix_released) = if release_minted {
            (compacted_history, true)
        } else if prefix_len == 0 {
            (
                compacted_history,
                self.compaction
                    .prefix_released
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        } else {
            let child_files = {
                let agent = self.agent.borrow();
                a1_child_files(
                    compaction_state_context.cwd_generation,
                    agent.agents_md_user_reminder().is_some(),
                    &agent.prompt_context().agents_md_files,
                )
            };
            self.resolve_forked_compacted_history(
                &conversation,
                compacted_history,
                prefix_len,
                tokens_before,
                settings,
                &pending_exchange,
                child_files,
            )
        };
        if let Some(template) = switch.and_then(|switch| switch.template.as_deref()) {
            self.rewrite_model_switch_system(&mut compacted_history, template);
        }
        let remaining = unseen_tail_room(settings, &compacted_history, compaction_tool_tokens);
        let Some(tail) =
            fuigo_chat_state::compaction_utils::fit_unseen_tail(pending_exchange, remaining)
        else {
            if switching {
                return Err(crate::acp_error::compaction(
                    "The latest messages do not fit the target model.",
                ));
            }
            // Message text is never cut: history stays as it is and the request takes the usual overflow path.
            return Err(self
                .abort_unseen_messages_do_not_fit(
                    tokens_before,
                    context_window,
                    &settings.key,
                    &conversation,
                )
                .await);
        };
        fuigo_chat_state::compaction_utils::append_unseen_tail(
            &mut compacted_history,
            tail,
            &conversation,
        );
        let original_head_withheld = conversation
            .iter()
            .any(ConversationItem::project_files_withheld);
        let before = fuigo_chat_state::estimate_request_tokens(
            &fuigo_chat_state::compaction_utils::drop_peer_state_markers(conversation),
            &[],
        );
        if switching
            && (fuigo_chat_state::estimate_request_tokens(&compacted_history, &[])
                > settings.request_limit
                || settings.sampling.max_request_bytes.is_some_and(|limit| {
                    fuigo_chat_state::estimate_text_request_bytes(&compacted_history, &[])
                        > limit.get()
                }))
        {
            return Err(crate::acp_error::compaction(
                "The compacted history does not fit the target model.",
            ));
        }
        let stale_settings = if switching {
            self.compaction_settings_changed(settings)
        } else {
            *self.compaction.threshold_source.borrow() != settings.key.source
        };
        if stale_settings {
            return Err(crate::acp_error::compaction(
                "stale compaction candidate: settings changed",
            ));
        }
        // The idle step check, again just before the commit.
        if idle && self.idle_step_stopped() {
            if cancel.is_cancelled() {
                return self.emit_compact_cancelled(false).await;
            }
            return Err(crate::acp_error::compaction(
                "idle compaction stopped before its commit",
            ));
        }
        #[cfg(test)]
        if idle {
            let hold = self.compaction.idle.hold_before_commit.take();
            if let Some((reached, release)) = hold {
                let _ = reached.send(());
                let _ = release.await;
            }
        }
        if let Some(switch) = switch {
            self.settle_switch_usage(&switch.control).await;
            switch.control.check()?;
            if self.compaction_settings_changed(settings) {
                return Err(crate::acp_error::compaction(
                    "Compaction settings changed before saving",
                ));
            }
        }
        let segment = self.compaction_segment(segment_messages, &generate_session_compact);
        let segments_queued = u32::from(segment.is_some());
        let committed = self
            .persist_compaction_checkpoint(
                compacted_history,
                compaction_epoch,
                prompt_index_at_compaction,
                auto_continue,
                original_user_info,
                original_head_withheld,
                cancel.clone(),
                if prefix_released { 0 } else { prefix_len },
                segment,
                switch.map(|switch| switch.control.clone()),
            )
            .await;
        if let Err(CommitFailure::Stale(_)) = &committed
            && idle
        {
            // A turn, a rewind or a credential refresh moved the history on: the idle attempt is skipped.
            self.compaction.idle.skip.set(Some("skipped_stale"));
        }
        committed.map_err(CommitFailure::into_error)?;
        if let Some(left_out) = staged_left_out {
            self.compaction.left_out.replace(left_out.into_inner());
            self.signals_handle().record_compaction(tokens_before);
        }
        if withheld {
            self.withheld_pending.set(true);
        }
        persist_request(Some(&generate_session_compact), None);
        // The compacted history carries the live objective, but the rules cue that set the goal is gone:
        // the next sample must see the next-step continuation, not nothing (or a stale create-style cue)
        self.reseed_active_goal_after_compaction().await;
        let new_len = self.chat_state_handle.get_conversation_len().await;
        self.compaction
            .prefix_released
            .store(prefix_released, Relaxed);
        if !switching {
            self.note_size_after_compaction(settings).await;
        }
        if auto_trigger && !switching {
            let committed = self.chat_state_handle.get_conversation_for_model().await;
            self.validate_compaction(
                settings,
                before,
                fuigo_chat_state::estimate_request_tokens(&committed, &[]),
            );
        } else {
            self.clear_sticky_compaction_suppression();
        }
        self.last_idle_flush_conversation_len
            .store(new_len, std::sync::atomic::Ordering::Relaxed);
        self.memory
            .context_injected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if self.memory.is_enabled() {
            tracing::info!(target: fuigo_telemetry::memory_log::TARGET, "MEMORY_COMPACT: post-compaction reset, next turn re-checks injection (search only if no block persisted)");
        }
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::PlanState(
                crate::tools::todo::TodoState::default(),
            ));
        // Bridge handle first: no `Ref<Agent>` may be parked at these awaits (see
        // `tool_names_by_kind`).
        let bridge = self.tool_bridge_handle();
        bridge.on_agents_md_compaction().await;
        bridge.on_skill_discovery_compaction().await;
        self.rearm_failed_server_announcements().await;
        self.plan_mode.lock().reset_after_compaction();
        self.persist_plan_mode_state();
        self.dispatch_hook(
            fuigo_hooks::event::HookEventName::PostCompact,
            fuigo_hooks::event::HookPayload::PostCompact {
                source: compact_source.into(),
            },
            None,
            None,
        )
        .await;
        let tokens_after = self.chat_state_handle.get_total_tokens().await;
        {
            let span = tracing::Span::current();
            span.record("compaction_tokens_after", tokens_after as i64);
            span.record(
                "compaction_summary_chars",
                compact_output.content.chars().count() as i64,
            );
            span.record("compaction_attempts", telemetry.attempts as i64);
            span.record(
                "compaction_degenerate_rejections",
                telemetry.degenerate_rejections as i64,
            );
            span.record(
                "compaction_input_overflow_rejections",
                input_overflow_rejections as i64,
            );
            span.record(
                "compaction_deterministic_rejections",
                telemetry.deterministic_rejections as i64,
            );
            span.record(
                "compaction_transient_rejections",
                telemetry.transient_rejections as i64,
            );
            let stop_reason = compact_output.stop_reason.as_deref().unwrap_or("stop");
            span.record("compaction_stop_reason", stop_reason);
            let outcome = if compact_output.truncated {
                CompactionOutcome::Truncated
            } else {
                CompactionOutcome::Success
            };
            span.record("compaction_outcome", outcome.as_str());
            span.record("compaction_delta_count", compact_output.delta_count as i64);
            if let Some(ms) = compact_output.ttft_ms {
                span.record("compaction_ttft_ms", ms as i64);
            }
            if let Some(ms) = compact_output.stream_ms {
                span.record("compaction_stream_ms", ms as i64);
            }
            if let Some(ms) = compact_output.itl_max_ms {
                span.record("compaction_itl_max_ms", ms as i64);
            }
        }
        compaction.complete(
            fuigo_telemetry::events::CompactionCompleteStats {
                tokens_after,
                two_pass_used,
                segments_queued,
                degenerate_retries: telemetry.degenerate_rejections,
                input_overflow_retries: input_overflow_rejections,
            },
            fuigo_telemetry::events::CompactionTiming {
                model_wait_ms: compact_output.model_wait_ms(),
                pre_compaction_ms: Some(pre_compaction_ms),
                post_compaction_ms: Some(post_compaction_ms),
            },
        );
        Ok(())
    }
    pub(crate) fn should_auto_compact(
        total_tokens: u64,
        context_window: std::num::NonZeroU64,
        threshold: u8,
    ) -> Option<AutoCompactTriggerInfo> {
        let cw = context_window.get();
        if fuigo_token_estimation::exceeds_threshold(total_tokens, cw, threshold) {
            let percentage = fuigo_token_estimation::usage_percentage_u8(total_tokens, cw);
            Some(AutoCompactTriggerInfo {
                tokens_used: total_tokens,
                context_window: cw,
                percentage,
                idle: false,
            })
        } else {
            None
        }
    }
    /// The estimate exceeds the window the failed response reported, and suppression leaves overflow recovery open.
    pub(crate) async fn should_compact_on_error(
        &self,
        err: &fuigo_sampler::SamplingErrorInfo,
    ) -> bool {
        !self.overflow_recovery_suppressed()
            && self.estimate_exceeds_error_context_window(err).await
    }

    /// Measured ineffectiveness still lets an overflow rearm compaction; other suppression does not.
    fn overflow_recovery_suppressed(&self) -> bool {
        self.compaction.is_suppressed() && self.compaction.ineffective.borrow().is_none()
    }

    pub(super) async fn overflow_compaction_attempt(
        &self,
        err: &fuigo_sampler::SamplingErrorInfo,
    ) -> Option<AutoCompactAttempt> {
        use fuigo_sampler::SamplingErrorKind;
        if self.overflow_recovery_suppressed() {
            return None;
        }
        let overflow = if self.should_compact_on_error(err).await {
            err.model_metadata.as_ref().and_then(|m| m.context_window)
        } else {
            None
        };
        if overflow.is_none()
            && (matches!(
                err.kind,
                SamplingErrorKind::Auth | SamplingErrorKind::RateLimited
            ) || !error_names_context_overflow(err))
        {
            return None;
        }
        let tokens = self.chat_state_handle.get_estimated_total_tokens().await;
        let done = self.compaction.overflow_compactions_since_response.get();
        if done >= MAX_CONSECUTIVE_OVERFLOW_COMPACTIONS {
            tracing::warn!(
                done,
                "context overflow persists after {MAX_CONSECUTIVE_OVERFLOW_COMPACTIONS} consecutive compactions; surfacing the error"
            );
            return None;
        }
        let (cfg, _) = self.raw_compaction_snapshot().await?;
        let reported_window = overflow.unwrap_or(cfg.context_window.get());
        let cfg = self
            .lower_compaction_window(err, reported_window, cfg)
            .await;
        let mut settings =
            self.compaction_settings(cfg, self.chat_state_handle.sampling_config_revision());
        settings.size_refused = err.status_code == Some(413);
        self.refresh_ineffective_compaction(&settings).await;
        (!self.compaction.is_suppressed()).then(|| settings.attempt(tokens))
    }

    /// The request's token estimate exceeds the failed response's reported context window.
    /// This probable-overflow signal is shared by compact-and-resubmit and the mid-salvage truncated-complete arm.
    /// The latter must see overflows even while compaction is suppressed.
    pub(crate) async fn estimate_exceeds_error_context_window(
        &self,
        err: &fuigo_sampler::SamplingErrorInfo,
    ) -> bool {
        let Some(ref metadata) = err.model_metadata else {
            return false;
        };
        let Some(context_window) = metadata.context_window else {
            return false;
        };
        if context_window == 0 {
            return false;
        }
        let estimated_total = self.chat_state_handle.get_estimated_total_tokens().await;
        estimated_total > context_window
    }
    /// Includes the provider count and estimated items added since, such as pending tool results.
    pub(super) async fn compaction_pressure(&self) -> Option<(CompactionSettings, u64)> {
        let estimated = self.chat_state_handle.get_estimated_total_tokens().await;
        let settings = self.compaction_sampling_snapshot().await?;
        self.refresh_ineffective_compaction(&settings).await;
        Some((settings, estimated))
    }

    #[cfg(test)]
    pub(super) async fn check_auto_compact_needed(&self) -> Option<AutoCompactAttempt> {
        let (settings, estimated) = self.compaction_pressure().await?;
        self.check_compaction_trigger(settings, estimated).await
    }

    pub(super) fn check_compaction_pressure(
        &self,
        settings: CompactionSettings,
        estimated: u64,
    ) -> Option<AutoCompactAttempt> {
        self.signals_handle()
            .update_context_usage(estimated, settings.key.window);
        if self.compaction.is_suppressed() || self.memory.is_flushing.load(Relaxed) {
            return None;
        }
        if self.compaction.force_compact.swap(false, Relaxed) {
            return Some(settings.attempt(estimated));
        }
        let trigger = Self::should_auto_compact(
            estimated,
            settings.sampling.context_window,
            settings.key.threshold,
        )?;
        tracing::info!(model = %settings.key.model, estimated, window = settings.key.window, "Pre-sampling auto-compaction triggered");
        Some(AutoCompactAttempt { trigger, settings })
    }

    /// Check if the latest tool outputs pushed the request over the window.
    pub(super) async fn check_preflight_overflow(&self) -> Option<AutoCompactAttempt> {
        let (settings, estimated) = self.compaction_pressure().await?;
        if self.compaction.is_suppressed() || estimated <= settings.key.window {
            return None;
        }
        tracing::warn!(estimated, window = settings.key.window, model = %settings.key.model,
            "CONTEXT_OVERFLOW_PREFLIGHT: estimated tokens exceed context window after tool call outputs");
        Some(settings.attempt(estimated))
    }

    /// Clear context-dependent failure suppression on a model switch and compact proactively on a smaller window.
    pub(crate) async fn maybe_compact_on_model_switch(self: &Arc<Self>) -> Result<(), acp::Error> {
        self.refresh_token_if_expired().await;
        let Some(prev) = self.compaction.previous_model.take() else {
            return Ok(());
        };
        let Some((settings, estimated)) = self.compaction_pressure().await else {
            return Ok(());
        };
        if settings.key.model == prev.model_slug {
            return Ok(());
        }
        let _ = self
            .compaction
            .auto_compact_suppressed
            .fetch_update(Relaxed, Relaxed, |state| {
                matches!(state, SUPPRESS_STICKY | SUPPRESS_TURN).then_some(SUPPRESS_NONE)
            });
        if self.compaction.is_suppressed()
            || prev.context_window <= settings.key.window
            || !fuigo_token_estimation::exceeds_threshold(
                estimated,
                settings.key.window,
                settings.key.threshold,
            )
        {
            return Ok(());
        }
        tracing::info!(from = %prev.model_slug, to = %settings.key.model, window = settings.key.window, "Proactive model-switch compaction");
        if let Err(e) = self
            .run_auto_compaction(settings.attempt(estimated), false)
            .await
        {
            tracing::error!(error = %crate::sampling::error::acp_error_text(&e), "Model-switch compaction failed");
            if self.is_terminal_prompt_refusal(&e) {
                return Err(e);
            }
            if Self::is_auth_compact_error(&e) {
                return Err(self.surface_compact_auth_failure(e).await);
            }
        }
        Ok(())
    }
    /// Record the current model for model-switch detection on the next turn.
    pub(crate) async fn record_turn_model(&self) {
        if let Some(cfg) = self.chat_state_handle.get_sampling_config().await {
            self.compaction.previous_model.set(Some(
                crate::session::compaction_config::PreviousModelInfo {
                    model_slug: cfg.model.clone(),
                    context_window: cfg.context_window.get(),
                },
            ));
        }
    }
    pub(super) async fn run_switch_summary(
        &self,
        control: &Arc<SwitchControl>,
        target: &fuigo_sampler::SamplerConfig,
        config: &SamplingConfig,
        threshold: &crate::session::AutoCompactThreshold,
        catalog_key: Option<&str>,
        template: Option<String>,
    ) -> Result<fuigo_chat_state::Credentials, acp::Error> {
        use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
        let session_id = self.session_info.id.0.as_ref();
        let mut parks = quiesce::subscribe();
        let parked = async {
            while !quiesce::is_tree_holding(session_id) {
                if parks.changed().await.is_err() {
                    break;
                }
            }
            switch_summary_error(false, "The session is parking. Try again when it resumes.")
        };
        let prepare = async {
            self.abort_and_clear_prefire().await;
            if self.compaction.cancel.is_held() {
                return Err(crate::acp_error::compaction(
                    "A compaction is already running.",
                ));
            }
            let mut settings = self.compaction_settings_for(
                config.clone(),
                self.chat_state_handle.sampling_config_revision(),
                threshold.clone(),
                true,
            );
            let credentials_revision = self.chat_state_handle.credentials_revision();
            let mut credentials = self.model_switch_credentials(target).await;
            use crate::agent::auth_method::ModelByok;
            let (byok, provider) = {
                let models = self.models_manager.models();
                let row = catalog_key.and_then(|key| models.get(key)).or_else(|| {
                    let mut matching = models.values().filter(|row| {
                        row.info.model == config.model && row.info.base_url == config.base_url
                    });
                    let row = matching.next()?;
                    matching.next().is_none().then_some(row)
                });
                let byok = match row {
                    Some(row) if row.has_own_credentials() => ModelByok::Byok,
                    Some(_) => ModelByok::NotByok,
                    None => ModelByok::Unknown,
                };
                (
                    byok,
                    row.and_then(|row| row.effective_auth_provider()).cloned(),
                )
            };
            if let Some(provider) = provider
                && let Some(key) = provider
                    .ensure_fresh_token(credentials.api_key.as_deref())
                    .await
                    .rotated()
            {
                credentials.api_key = Some(key);
            }
            let sampler = self
                .reconstruct_full_config_from(
                    config.clone(),
                    credentials.clone(),
                    CallRole::Side,
                    settings.key.threshold,
                    Some((target, byok)),
                )
                .await;
            settings.switch = Some(SwitchSummary {
                sampler: Box::new(sampler),
                control: control.clone(),
                credentials_revision,
                template,
            });
            let before = self.chat_state_handle.get_total_tokens().await;
            StepSends::run_compaction(self.run_compact_inner(
                None,
                None,
                fuigo_telemetry::events::CompactionTrigger::Auto,
                true,
                &settings,
                false,
            ))
            .await?;
            self.compaction.count.fetch_add(1, Relaxed);
            self.send_fuigo_notification(FuigoSessionUpdate::AutoCompactCompleted {
                tokens_before: Some(before),
                tokens_after: self.chat_state_handle.get_total_tokens().await,
                elapsed_ms: None,
                summary_preview: None,
            })
            .await;
            Ok(credentials)
        };
        let result = async {
            tokio::pin!(prepare);
            let stop = tokio::select! {
                biased;
                error = control.stopped() => error,
                error = parked => error,
                result = &mut prepare => return result,
            };
            if control.checkpoint.abandon() {
                control.stop();
                let settling = control.billing.lock().unwrap().settled;
                if settling {
                    let _ = prepare.await;
                }
                Err(stop)
            } else {
                prepare.await
            }
        }
        .await;
        self.settle_switch_usage(control).await;
        result.map_err(|error| {
            let code = error.data.as_ref().and_then(|data| data["code"].as_str());
            if code == Some("model_switch_summary") || switch_outcome_unknown(&error) {
                return error;
            }
            if control.checkpoint.abandon() && let Err(stopped) = control.check() {
                return stopped;
            }
            tracing::warn!(error = %crate::sampling::error::acp_error_text(&error), "Model change summary refused");
            switch_summary_error(false, "The history summary could not be completed or saved. Try again.")
        })
    }

    async fn settle_switch_usage(&self, control: &Arc<SwitchControl>) {
        use crate::extensions::notification::PromptUsage;
        use crate::session::usage_file::UsageSummary;

        let mut ledger = {
            let mut bill = control.billing.lock().unwrap();
            if std::mem::replace(&mut bill.settled, true) {
                return;
            }
            match bill.ledger.take() {
                Some(ledger) => ledger,
                None if bill.liable => fuigo_chat_state::UsageLedger {
                    incomplete: true,
                    ..Default::default()
                },
                None => return,
            }
        };
        let applied = self
            .chat_state_handle
            .record_subagent_usage(
                ledger
                    .by_model
                    .iter()
                    .map(|(model, totals)| (model.clone(), totals.clone()))
                    .collect(),
                false,
                ledger.incomplete,
            )
            .await;
        ledger.incomplete |= !applied;
        let (respond_to, saved) = tokio::sync::oneshot::channel();
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::SwitchUsage {
                delta: UsageSummary::from_ledger(&ledger),
                control: control.clone(),
                respond_to,
            });
        if !matches!(saved.await, Ok(Ok(()))) {
            ledger.mark_incomplete();
            self.emit_switch_warning("Fuigo could not confirm saving the history summary's usage.")
                .await;
        }
        control.billing.lock().unwrap().reply =
            PromptUsage::project_from_ledger(Some(&ledger), false);
    }

    /// Compact without auto-continue. The outer turn loop rebuilds and retries.
    /// Emits telemetry (`auto_compact_fired`) and UI notifications automatically.
    #[tracing::instrument(
        name = "session.compact",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            trigger = "auto",
            mode = tracing::field::Empty,
            detail = tracing::field::Empty,
            pre_tokens = tracing::field::Empty,
            post_tokens = tracing::field::Empty,
            success = tracing::field::Empty,
            error = tracing::field::Empty,
        )
    )]
    pub(super) async fn run_auto_compaction(
        self: &Arc<Self>,
        attempt: AutoCompactAttempt,
        lossy_input: bool,
    ) -> Result<(), acp::Error> {
        if StepSends::summary_room() == 0 {
            return Ok(());
        }
        let AutoCompactAttempt {
            trigger: trigger_info,
            settings,
        } = attempt;
        use crate::extensions::notification::SessionUpdate as FuigoSessionUpdate;
        // While a load-time repair owes its backup the compaction would be refused, so nothing is started: no "started"
        // note, no memory-save request, no summary request. The first refusal since the backup became owed says why; the
        // later ones return the same refusal quietly until the backup can be made (P123, K14).
        if let Err(refused) = crate::session::storage::jsonl::load_repair::refused_auto_compaction(
            &self.session_info,
            self.rebuild_spec.session_writer.as_ref(),
        ) {
            if let Some(note) = refused.note {
                tracing::warn!(session_id = %self.session_info.id, error = %refused.refusal, "auto-compaction refused");
                self.send_fuigo_notification(FuigoSessionUpdate::AutoCompactFailed { error: note })
                    .await;
            } else {
                tracing::debug!(session_id = %self.session_info.id, "auto-compaction refused again (backup still owed)");
            }
            return Err(crate::acp_error::compaction(refused.refusal));
        }
        let _cancel_scope = self.compaction.cancel.enter_auto(trigger_info.idle);
        self.record_compaction_variant();
        let tokens_before = self.chat_state_handle.get_total_tokens().await;
        tracing::Span::current().record("pre_tokens", tokens_before as i64);
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::AutoCompactFired {
            tokens_before: trigger_info.tokens_used,
            percentage: trigger_info.percentage,
        });
        let idle = trigger_info.idle;
        // Idle ((4)): no Started, since the terminal holds the user's next prompt until an outcome and an idle
        // cancel sends none; no memory flush, a model call idle compaction did not budget. It counts as a compaction
        // only once its commit landed (REVIEW-2 item 12).
        if !idle {
            self.signals_handle()
                .record_compaction(trigger_info.tokens_used);
            self.send_fuigo_notification(FuigoSessionUpdate::AutoCompactStarted {
                tokens_used: trigger_info.tokens_used,
                context_window: trigger_info.context_window,
                percentage: trigger_info.percentage,
                reason: format!("Context window {}% full", trigger_info.percentage),
            })
            .await;
            self.maybe_pre_compaction_flush(
                trigger_info.tokens_used,
                &settings,
                "pre_compact_on_error",
            )
            .await;
        }
        let compact_start = std::time::Instant::now();
        let result = self
            .run_compact_inner(
                None,
                None,
                fuigo_telemetry::events::CompactionTrigger::Auto,
                lossy_input,
                &settings,
                idle,
            )
            .await;
        let elapsed_ms = compact_start.elapsed().as_millis() as i64;
        match result {
            Ok(()) => {
                if idle {
                    self.compaction
                        .count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.signals_handle()
                        .record_compaction(trigger_info.tokens_used);
                }
                let tokens_after = self.chat_state_handle.get_total_tokens().await;
                let span = tracing::Span::current();
                span.record("post_tokens", tokens_after as i64);
                span.record("success", true);
                self.send_fuigo_notification(FuigoSessionUpdate::AutoCompactCompleted {
                    tokens_before: Some(trigger_info.tokens_used),
                    tokens_after,
                    elapsed_ms: Some(elapsed_ms),
                    summary_preview: None,
                })
                .await;
                self.emit_status_snapshot_detached();
                Ok(())
            }
            Err(e) => {
                let span = tracing::Span::current();
                span.record("success", false);
                span.record("error", crate::sampling::error::acp_error_text(&e).as_str());
                // A Flux STOP/PAUSE on this call ended the prompt: hand back that refusal itself. Idle has no prompt to end.
                let e = if idle {
                    e
                } else {
                    self.end_prompt_on_compaction_refusal(e).await
                };
                if self.is_terminal_prompt_refusal(&e) {
                    return Err(e);
                }
                // Every compaction error carries object `data` with the typed `kind` discriminator
                // (`compact_error_data`), so the discriminator above is the whole test. The old
                // text match on a bare-string `data` had nothing left to read.
                let cancelled = self.compaction.cancel.is_cancelled()
                    || matches!(
                        crate::session::helpers::session_compact::compact_error_kind(&e),
                        Some(crate::session::helpers::session_compact::CompactErrorKind::Cancelled)
                    );
                // An idle attempt the history moved on under, or one a step check stopped, failed at nothing.
                let skipped = idle && self.compaction.idle.skip.get().is_some();
                if !cancelled && !skipped && !self.compaction.is_suppressed() {
                    self.send_fuigo_notification(FuigoSessionUpdate::AutoCompactFailed {
                        error: Self::failure_with_retry_guidance(
                            &crate::sampling::error::acp_error_message(&e),
                        ),
                    })
                    .await;
                }
                Err(e)
            }
        }
    }
    #[cfg(test)]
    pub(crate) async fn run_compact_only(
        self: &Arc<Self>,
        trigger: AutoCompactTriggerInfo,
        lossy_input: bool,
    ) -> Result<(), acp::Error> {
        let settings = self.compaction_sampling_snapshot().await.unwrap();
        self.run_auto_compaction(AutoCompactAttempt { trigger, settings }, lossy_input)
            .await
    }

    /// Persist a compaction request artifact for offline prompt iteration.
    ///
    /// Writes `{session_dir}/compaction_requests/{request_id}.json`.
    /// The file holds the exact ConversationItem list sent to the compaction model plus the summary (or final error) it produced.
    /// The file rides on the post-turn session archive to cloud storage via the existing per-turn upload pipeline.
    ///
    /// `created_at` is taken from the caller-supplied `started_at` (captured before the retry loop) rather than `Utc::now()` here.
    /// Transient retries then don't skew the timestamp away from when the call actually started.
    ///
    /// Best-effort: send-failures are logged at `warn` and never shown to the user, because the artifact is purely for offline analysis.
    #[allow(clippy::too_many_arguments)]
    fn persist_compaction_request_artifact(
        &self,
        chat_history: Vec<ConversationItem>,
        tools: Vec<fuigo_sampling_types::ToolSpec>,
        user_context: Option<&str>,
        use_short_prompt: bool,
        model: &str,
        trigger: fuigo_telemetry::events::CompactionTrigger,
        summary: Option<&str>,
        error: Option<&acp::Error>,
        attempts: u32,
        attempt_details: Vec<CompactionAttempt>,
        started_at: String,
    ) {
        use crate::extensions::notification::CompactionRequestFile;
        let request_id = uuid::Uuid::new_v4().to_string();
        let trigger_str = match trigger {
            fuigo_telemetry::events::CompactionTrigger::Manual => "manual",
            fuigo_telemetry::events::CompactionTrigger::Auto => "auto",
        };
        let prompt_variant = if use_short_prompt {
            "short"
        } else {
            "detailed"
        };
        let error_str = error.map(compaction_artifact_error_text);
        // P70b: `compaction_requests/*.json` is a persisted sink. (The line above is pinned verbatim by
        // `error_data_guard_tests`; the scrub is a separate statement.)
        let error_str = error_str.map(fuigo_telemetry::sent_credentials::scrub_owned);
        let artifact = CompactionRequestFile {
            schema_version: 2,
            request_id,
            created_at: started_at,
            trigger: trigger_str.to_owned(),
            prompt_variant: prompt_variant.to_owned(),
            model: model.to_owned(),
            user_context: user_context.map(str::to_owned),
            chat_history,
            tools,
            summary: summary.map(str::to_owned),
            error: error_str,
            attempts,
            attempt_details,
        };
        if self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::CompactionRequest(artifact))
            .is_err()
        {
            tracing::warn!(
                session_id = %self.session_info.id.0,
                "Failed to send compaction request artifact to persistence channel"
            );
        }
    }
    /// Persist a compaction checkpoint.
    /// Writes the compacted history to a separate file and records a `CompactionCheckpoint` marker in `updates.jsonl`.
    ///
    /// `auto_continue` should be `Some` when this compaction was triggered by auto-compact and an auto-continue prompt will follow.
    async fn persist_compaction_checkpoint(
        &self,
        compacted_history: Vec<ConversationItem>,
        epoch: u64,
        prompt_index_at_compaction: usize,
        auto_continue: Option<crate::extensions::notification::AutoContinueInfo>,
        original_user_info: Option<String>,
        original_head_withheld: bool,
        cancel: tokio_util::sync::CancellationToken,
        inherited_prefix_len: usize,
        segment: Option<crate::extensions::notification::CompactionSegmentFile>,
        control: Option<Arc<SwitchControl>>,
    ) -> Result<(), CommitFailure> {
        use crate::extensions::notification::{
            CompactionCheckpointFile, CompactionCheckpointInfo, SessionUpdate as FuigoSessionUpdate,
        };
        let checkpoint_id = uuid::Uuid::new_v4().to_string();
        let checkpoint_file = format!("compaction_checkpoints/{checkpoint_id}.json");
        let created_at = chrono::Utc::now().to_rfc3339();
        let file_data = CompactionCheckpointFile {
            checkpoint_id: checkpoint_id.clone(),
            prompt_index_at_compaction,
            compacted_history: compacted_history.to_vec(),
            inherited_prefix_len: Some(inherited_prefix_len),
            schema_version: 1,
            created_at: created_at.clone(),
            original_user_info,
            original_head_withheld,
            reread_file_paths: vec![],
        };
        let info = CompactionCheckpointInfo {
            checkpoint_id,
            prompt_index_at_compaction,
            checkpoint_file,
            auto_continue,
            schema_version: 1,
            created_at,
        };
        let activation = crate::session::storage::SessionUpdate::Fuigo(Box::new(
            crate::extensions::notification::SessionNotification {
                session_id: self.session_info.id.clone(),
                update: FuigoSessionUpdate::CompactionCheckpoint(Box::new(info)),
                meta: Some(self.build_notification_meta()),
            },
        ));
        let persistence_tx = self.notifications.persistence_tx.clone();
        let persist_cancel = cancel.clone();
        let switch = control.clone();
        let switching = switch.is_some();
        use fuigo_chat_state::commands::CompactionCommitError;
        let result = self
            .chat_state_handle
            .commit_compaction(epoch, compacted_history, cancel, async move {
                let mut segment = segment.map(|mut segment| {
                    segment.checkpoint =
                        Some((file_data.checkpoint_id.clone(), prompt_index_at_compaction));
                    segment
                });
                if !switching && let Some(segment) = segment.take() {
                    let _ = persistence_tx.send(PersistenceMsg::CompactionSegment(segment));
                }
                let (respond_to, ack) = tokio::sync::oneshot::channel();
                persistence_tx
                    .send(PersistenceMsg::CommitCompactionAndAck {
                        checkpoint: file_data,
                        activation,
                        cancel: persist_cancel,
                        control,
                        respond_to,
                    })
                    .map_err(|_| {
                        CompactionCommitError::NotCommitted(std::io::Error::other(
                            "compaction persistence actor stopped",
                        ))
                    })?;
                let result = ack.await.map_err(|_| {
                    let error =
                        std::io::Error::other("compaction persistence acknowledgement lost");
                    if switching {
                        CompactionCommitError::Indeterminate(error)
                    } else {
                        CompactionCommitError::NotCommitted(error)
                    }
                })?;
                if matches!(&result, Ok(()) | Err(CompactionCommitError::Committed(_)))
                    && let Some(segment) = segment
                {
                    let _ = persistence_tx.send(PersistenceMsg::CompactionSegment(segment));
                }
                result
            })
            .await;
        match result {
            Ok(()) => {}
            Err(CompactionCommitError::Committed(error)) if switching => {
                tracing::warn!(%error, "Switch summary committed with a save warning");
                self.emit_switch_warning(
                    "The model changed, but saving its history summary reported an error.",
                )
                .await;
            }
            Err(CompactionCommitError::Indeterminate(error))
                if switch.is_some_and(|control| !control.checkpoint.abandon()) =>
            {
                tracing::warn!(%error, "Switch summary outcome unavailable");
                let message = "The session closed because Fuigo could not confirm whether the history summary was saved.";
                return Err(CommitFailure::Other(acp::Error::new(-32603, message).data(
                    crate::acp_error::error_data_with_fields(
                        crate::acp_error::AcpErrorKind::Internal,
                        message,
                        serde_json::json!({"code": "model_switch_outcome_unknown"}),
                    ),
                )));
            }
            Err(
                CompactionCommitError::NotCommitted(error)
                | CompactionCommitError::Committed(error)
                | CompactionCommitError::Indeterminate(error),
            ) => {
                let stale = fuigo_chat_state::commands::StaleCompactionCandidate::is(&error);
                let error =
                    crate::acp_error::compaction(format!("compaction commit failed: {error}"));
                return Err(if stale {
                    CommitFailure::Stale(error)
                } else {
                    CommitFailure::Other(error)
                });
            }
        }
        tracing::info!(
            prompt_index_at_compaction,
            "Persisted compaction checkpoint"
        );
        Ok(())
    }
}
/// The least the unread tail of `conversation` can be fitted to beside a summary (the size refusal's measure, the same
/// one the check before the second pass uses).
fn unseen_message_floor(conversation: &[ConversationItem]) -> u64 {
    let carried = fuigo_chat_state::compaction_utils::extract_last_real_user_query(conversation);
    fuigo_chat_state::compaction_utils::unseen_tail_min_tokens(
        &fuigo_chat_state::compaction_utils::unseen_tail(conversation, false, carried.as_deref()),
    )
}

/// Why a compaction commit did not land: only `Stale` says the history moved on under it and nothing was written.
#[derive(Debug)]
enum CommitFailure {
    Stale(acp::Error),
    Other(acp::Error),
}

impl CommitFailure {
    fn into_error(self) -> acp::Error {
        match self {
            Self::Stale(error) | Self::Other(error) => error,
        }
    }
}

/// The failure text stored in a compaction request artifact.
/// The artifact used to copy `data` verbatim, which only ever worked while `data` was a bare string;
/// every compaction error now carries the object, so it reads the object's `message` like the rest of
/// the shell does (`acp_error_text`) instead of recording `<no error data>` for every failure.
/// The server's own error says the request was larger than the model accepts (token or request-size overflow).
/// A 429 that promises capacity later (`Retry-After`) with no structured size code is a per-minute budget, not an overflow.
pub(crate) fn error_names_context_overflow(err: &fuigo_sampler::SamplingErrorInfo) -> bool {
    if err.error_code.as_ref().is_some_and(|code| {
        code.as_str() == fuigo_sampling_types::CONTEXT_WINDOW_UNKNOWN_CODE
            || fuigo_sampling_types::is_rate_limit_error_code(code.as_str())
    }) {
        return false;
    }
    let size_coded = err
        .error_code
        .as_ref()
        .is_some_and(fuigo_sampling_types::ApiErrorCode::is_size_overflow);
    if err.status_code == Some(429) && err.retry_after_secs.is_some() && !size_coded {
        return false;
    }
    size_coded || is_context_length_error(&err.message)
}
fn compaction_artifact_error_text(error: &acp::Error) -> String {
    crate::sampling::error::acp_error_message(error)
}

#[cfg(test)]
mod artifact_error_text_tests {
    use super::compaction_artifact_error_text;
    use crate::session::helpers::session_compact::{
        COMPACT_CANCELLED_MSG, CompactErrorKind, compact_error_data, compact_error_kind,
    };
    use agent_client_protocol as acp;

    /// The offline artifact is the only record of why a compaction failed, so it must carry the reason.
    #[test]
    fn the_artifact_records_the_failure_message_not_a_placeholder() {
        let err = acp::Error::internal_error().data(compact_error_data(
            CompactErrorKind::Failed,
            "upstream refused the summary request",
        ));
        assert_eq!(
            compaction_artifact_error_text(&err),
            "upstream refused the summary request"
        );
    }

    /// The auto-compaction cancel check reads the typed discriminator alone. Its old third arm matched
    /// the cancel phrase inside a bare-string `data`, a shape no compaction error has any more.
    #[test]
    fn a_cancelled_compaction_is_recognised_from_typed_data_alone() {
        let err = crate::session::helpers::session_compact::CompactFailure::cancelled_error();
        assert!(
            err.data.as_ref().is_some_and(|d| d.is_object()),
            "compaction `data` is an object, so a string match on it is dead: {err:?}"
        );
        assert_eq!(
            compact_error_kind(&err),
            Some(CompactErrorKind::Cancelled),
            "{err:?}"
        );
        assert_eq!(compaction_artifact_error_text(&err), COMPACT_CANCELLED_MSG);
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
#[path = "compaction_inline_auto_compact_flow_tests.rs"]
pub(super) mod inline_auto_compact_flow_tests;

#[cfg(test)]
#[path = "acp_session_tests/instruction_provenance_tests.rs"]
mod instruction_provenance_tests;

impl SessionActor {
    /// Resolve two `${{ tools.by_kind.* }}` templates to tool names for a compaction summary.
    ///
    /// Takes the bridge handle first ([`Self::tool_bridge_handle`]) so no `RefCell::Ref<Agent>`
    /// is alive while `render_prompt` waits on the toolset's resource lock: the zero-turn harness
    /// rebuild (`/model` to an incompatible agent type) replaces the agent with `borrow_mut`, and a
    /// manual `/compact` runs as its own task, so the two can interleave at that await.
    /// An unresolved template (empty, or echoed back) is `None`.
    pub(super) async fn tool_names_by_kind(
        &self,
        first: &str,
        second: &str,
    ) -> (Option<String>, Option<String>) {
        let bridge = self.tool_bridge_handle();
        let empty = serde_json::json!({});
        let resolve =
            |rendered: Option<String>| rendered.filter(|s| !s.is_empty() && !s.contains("by_kind"));
        let first = resolve(bridge.render_prompt(first, &empty).await);
        let second = resolve(bridge.render_prompt(second, &empty).await);
        (first, second)
    }
}
