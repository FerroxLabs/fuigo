//! Idle compaction (C2, W-COMPACT-01): a session left idle with a large history is compacted before the user returns,
//! so the next turn does not resend the whole history after the prompt cache expired.
//! It reuses the two-pass machinery: pass-1 (NOTE₁) first, then one pass-2 apply. A third `impl SessionActor` block,
//! next to `compaction.rs`; the timer lives in the `idle_compact` extension.
use std::sync::Arc;

use super::SessionActor;
use super::compaction::PrefireOutcome;
use crate::session::compaction_config::IdleCompactState;
use crate::util::config::CompactionToolChoice;

/// Below this estimate a cold resend is cheap enough that an idle compaction would not pay for itself.
pub(super) const IDLE_COMPACT_MIN_TOKENS: u64 = 200_000;

/// The outcome of one idle attempt, recorded on the `session.idle_compaction` span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IdleCompactOutcome {
    Applied,
    /// A turn started (or the user stopped) during the apply; NOTE₁ is kept.
    Cancelled,
    /// Pass-1 or pass-2 failed: idle compaction is off for the rest of the session.
    Failed,
    Skipped(&'static str),
}

impl IdleCompactOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::Skipped(reason) => reason,
        }
    }
}

/// How long a turn start or a manual `/compact` waits for a cancelled idle apply to unwind. After it the waiter goes
/// on: the apply's model call and commit are guarded by its own cancelled token, and the shared scope is abandoned.
pub(super) const IDLE_APPLY_UNWIND_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

/// Clears [`IdleCompactState::applying`] however the apply ends, and wakes a turn start waiting for it.
struct ApplyingGuard<'a>(&'a IdleCompactState);

impl Drop for ApplyingGuard<'_> {
    fn drop(&mut self) {
        self.0.applying.set(false);
        self.0.unwound.notify_waiters();
    }
}

/// One idle attempt's bookkeeping: its token, the interruption count it started from, and why it stopped early.
struct AttemptGuard<'a>(&'a IdleCompactState);

impl<'a> AttemptGuard<'a> {
    fn begin(
        idle: &'a IdleCompactState,
        token: tokio_util::sync::CancellationToken,
        interruptions: u64,
    ) -> Self {
        idle.token.replace(Some(token));
        idle.attempt_interruptions.set(interruptions);
        idle.skip.set(None);
        Self(idle)
    }
}

impl Drop for AttemptGuard<'_> {
    fn drop(&mut self) {
        self.0.token.take();
    }
}

/// A user action that reads the history and writes it back outside a turn holds idle work off while it runs. When it
/// ends, an attempt that began meanwhile stops at its next step.
pub(super) struct IdleHold<'a>(&'a IdleCompactState);

impl Drop for IdleHold<'_> {
    fn drop(&mut self) {
        self.0.user_holds.set(self.0.user_holds.get() - 1);
        self.0
            .interruptions
            .set(self.0.interruptions.get().wrapping_add(1));
    }
}

impl SessionActor {
    /// The checks that never change during a session (or only turn idle compaction off): the extension arms no timer
    /// when they fail. The feature itself is read again each time.
    pub(super) fn idle_compaction_allowed(&self) -> bool {
        self.idle_compaction_enabled_now()
            && !self.compaction.idle.disabled_for_session.get()
            && !self.compaction.idle.closed.get()
            && !self.startup_hints.headless_session
            && !self.startup_hints.non_interactive
            && !self.attach_non_interactive.get()
            && !self.startup_hints.is_subagent
    }

    /// `features.idle_compaction` now: the session's own tiers as built, with the remote switch and the config key as
    /// this process last read them (a remote settings fetch, a config file reload). No network call.
    pub(super) fn idle_compaction_enabled_now(&self) -> bool {
        match self.startup_hints.idle_compaction_sources {
            Some(sources) => crate::util::config::idle_compaction_enabled_live(sources),
            None => self.startup_hints.idle_compaction,
        }
    }

    /// Why a running idle attempt must stop before its next model call or its commit: the session closed, the feature
    /// went off, the session parked, or a turn or a manual `/compact` started since the attempt began (also one that
    /// has already ended).
    pub(super) fn idle_step_refusal(&self) -> Option<&'static str> {
        let idle = &self.compaction.idle;
        if idle.closed.get() {
            return Some("skipped_closed");
        }
        if !self.idle_compaction_enabled_now() {
            return Some("skipped_feature_off");
        }
        if crate::session::quiesce::is_self_quiesced(self.session_info.id.0.as_ref()) {
            return Some("skipped_parked");
        }
        if idle.interruptions.get() != idle.attempt_interruptions.get() {
            return Some("skipped_turn_started");
        }
        if idle.user_holds.get() > 0 {
            return Some("skipped_user_action");
        }
        None
    }

    /// The idle step check for code inside the compaction: records the reason so the attempt ends Skipped, not Failed.
    pub(super) fn idle_step_stopped(&self) -> bool {
        let idle = &self.compaction.idle;
        if idle
            .token
            .borrow()
            .as_ref()
            .is_some_and(|t| t.is_cancelled())
        {
            return true;
        }
        match self.idle_step_refusal() {
            Some(reason) => {
                idle.skip.set(Some(reason));
                true
            }
            None => false,
        }
    }

    /// The running idle attempt's own token, for the compaction it runs.
    pub(super) fn idle_attempt_token(&self) -> Option<tokio_util::sync::CancellationToken> {
        self.compaction.idle.token.borrow().clone()
    }

    /// A turn start (or a manual `/compact`) cancels a running idle apply, so the prompt runs on the uncompacted history
    /// at once. Pass-1 is not cancelled: its NOTE₁ is what the next compaction would compute anyway; the attempt stops
    /// after it.
    /// Returns once the apply has unwound (its sample stops on the token): the turn's own compaction would otherwise
    /// join the still-held cancel scope and start already cancelled. The wait is bounded; after it the scope is
    /// abandoned and a late commit is refused on the apply's cancelled token.
    pub(super) async fn cancel_idle_apply(&self) {
        let idle = &self.compaction.idle;
        idle.interruptions
            .set(idle.interruptions.get().wrapping_add(1));
        if !idle.applying.get() {
            return;
        }
        let unwound = idle.unwound.notified();
        tokio::pin!(unwound);
        unwound.as_mut().enable();
        if let Some(token) = idle.token.borrow().as_ref() {
            token.cancel();
        }
        self.compaction.cancel.request_cancel();
        if idle.applying.get()
            && tokio::time::timeout(IDLE_APPLY_UNWIND_BOUND, unwound)
                .await
                .is_err()
        {
            tracing::warn!(
                session_id = %self.session_info.id.0,
                bound_ms = IDLE_APPLY_UNWIND_BOUND.as_millis() as u64,
                "cancelled idle compaction did not unwind in time; going on without it"
            );
            self.compaction.cancel.abandon();
        }
    }

    /// A user action that reads the history and writes it back outside a turn: a running idle apply is cancelled and
    /// waited for (the same bound as a turn start), and no idle step runs until the returned hold drops. Without it an
    /// idle commit between the read and the write would be overwritten by the uncompacted history it read.
    pub(super) async fn hold_idle_work(&self) -> IdleHold<'_> {
        self.cancel_idle_apply().await;
        let idle = &self.compaction.idle;
        idle.user_holds.set(idle.user_holds.get() + 1);
        IdleHold(idle)
    }

    /// The session is closing: a running idle apply is cancelled and no attempt starts any more. Nothing waits.
    pub(super) fn close_idle_compaction(&self) {
        let idle = &self.compaction.idle;
        idle.closed.set(true);
        idle.interruptions
            .set(idle.interruptions.get().wrapping_add(1));
        if let Some(token) = idle.token.borrow().as_ref() {
            token.cancel();
        }
        if idle.applying.get() {
            self.compaction.cancel.request_cancel();
        }
    }

    /// A `/compact` the user typed: a running idle apply is cancelled and waited for first, so it never races the
    /// user's own summary.
    pub(crate) async fn run_user_compact(
        self: &Arc<Self>,
        user_context: Option<String>,
    ) -> Result<(), agent_client_protocol::Error> {
        self.cancel_idle_apply().await;
        self.run_compact(user_context).await
    }

    async fn idle_session_busy(&self) -> bool {
        let state = self.state.lock().await;
        super::state_is_busy(&state)
    }

    /// One idle attempt. A failure turns idle compaction off for the session, so a broken route cannot respend each
    /// idle period.
    #[tracing::instrument(
        name = "session.idle_compaction",
        skip_all,
        fields(
            session_id = %self.session_info.id.0,
            idle = true,
            compaction_idle_outcome = tracing::field::Empty,
        )
    )]
    pub(super) async fn idle_compact(self: &Arc<Self>) -> IdleCompactOutcome {
        let outcome =
            fuigo_sampler::retry::StepSends::run_compaction(self.idle_compact_inner()).await;
        if outcome == IdleCompactOutcome::Failed {
            self.compaction.idle.disabled_for_session.set(true);
        }
        tracing::Span::current().record("compaction_idle_outcome", outcome.as_str());
        tracing::info!(target: "two_pass", outcome = outcome.as_str(), "idle compaction attempt");
        outcome
    }

    async fn idle_compact_inner(self: &Arc<Self>) -> IdleCompactOutcome {
        use IdleCompactOutcome::Skipped;
        if !self.idle_compaction_enabled_now() {
            return Skipped("skipped_feature_off");
        }
        if self.compaction.idle.disabled_for_session.get() {
            return Skipped("skipped_disabled");
        }
        if self.compaction.idle.closed.get() {
            return Skipped("skipped_closed");
        }
        if !self.two_pass_active() {
            return Skipped("skipped_two_pass_off");
        }
        if !self.idle_compaction_allowed() {
            return Skipped("skipped_non_interactive");
        }
        if self.compaction.is_suppressed()
            || crate::session::storage::jsonl::load_repair::backup_is_owed(&self.session_info)
        {
            return Skipped("skipped_suppressed");
        }
        if crate::session::quiesce::is_self_quiesced(self.session_info.id.0.as_ref()) {
            return Skipped("skipped_parked");
        }
        // Read before the busy check and the awaits after it: a turn starting in between is then counted, and pass one
        // is not paid beside it.
        let interruptions = self.compaction.idle.interruptions.get();
        if self.idle_session_busy().await {
            return Skipped("skipped_busy");
        }
        self.refresh_token_if_expired().await;
        let Some((settings, estimated)) = self.compaction_pressure().await else {
            return Skipped("skipped_no_model");
        };
        if estimated < IDLE_COMPACT_MIN_TOKENS {
            return Skipped("skipped_below_min");
        }
        // Idle work never starts beside another compaction (a manual `/compact`, a pass-1 still running).
        if self.compaction.cancel.is_held() {
            return Skipped("skipped_compaction_running");
        }
        // One cancel scope over both steps: a stop during pass-1 is a cancel, not a failure, and from the busy check on
        // every turn start reaches the apply.
        let (cancel, _cancel_scope) = self.compaction.cancel.enter();
        let _attempt = AttemptGuard::begin(&self.compaction.idle, cancel.clone(), interruptions);
        // Step 1: pass-1 through the prefire slot, so a turn starting meanwhile finds and reuses it.
        if !self.compaction.prefire.has_cache() {
            if let Some(reason) = self.idle_step_refusal() {
                return Skipped(reason);
            }
            if !self.compaction.prefire.try_begin() {
                return Skipped("skipped_pass1_in_flight");
            }
            let (done, pass1) = tokio::sync::oneshot::channel();
            let actor = Arc::clone(self);
            let pass1_settings = settings.clone();
            // Both passes share one allowance.
            let step = fuigo_sampler::retry::StepSends::current();
            let handle = tokio::task::spawn_local(step.scope(async move {
                let outcome = actor
                    .run_prefire_pass1(&pass1_settings, CompactionToolChoice::None, true)
                    .await;
                let _ = done.send(outcome);
            }));
            self.compaction.prefire.set_handle(handle);
            let pass1 = pass1.await;
            if cancel.is_cancelled() {
                return IdleCompactOutcome::Cancelled;
            }
            if let Some(reason) = self.compaction.idle.skip.get() {
                return Skipped(reason);
            }
            match pass1 {
                Ok(PrefireOutcome::SampleFailed | PrefireOutcome::EmptyNote1) => {
                    return IdleCompactOutcome::Failed;
                }
                Ok(_) => {}
                Err(_) => return Skipped("skipped_pass1_dropped"),
            }
        }
        // Step 2: only while still idle, and only if no turn started (and perhaps ended) during pass-1. `applying` is
        // set before the busy check, so a turn starting after it cancels.
        self.compaction.idle.applying.set(true);
        let _applying = ApplyingGuard(&self.compaction.idle);
        if self.idle_session_busy().await {
            return Skipped("skipped_turn_started");
        }
        if let Some(reason) = self.idle_step_refusal() {
            return Skipped(reason);
        }
        if !self.compaction.prefire.has_cache() {
            return Skipped("skipped_no_note1");
        }
        if cancel.is_cancelled() {
            return IdleCompactOutcome::Cancelled;
        }
        let mut attempt = settings.attempt(estimated);
        attempt.trigger.idle = true;
        match self.run_auto_compaction(attempt, false).await {
            Ok(()) => IdleCompactOutcome::Applied,
            Err(e)
                if cancel.is_cancelled()
                    || matches!(
                        crate::session::helpers::session_compact::compact_error_kind(&e),
                        Some(crate::session::helpers::session_compact::CompactErrorKind::Cancelled)
                    ) =>
            {
                IdleCompactOutcome::Cancelled
            }
            Err(_) => match self.compaction.idle.skip.get() {
                Some(reason) => Skipped(reason),
                None => IdleCompactOutcome::Failed,
            },
        }
    }
}

#[cfg(test)]
#[path = "compaction_idle_flow_tests.rs"]
mod idle_flow_tests;
