//! Compaction configuration and runtime state for the session actor.

use std::cell::Cell;
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// Auto-compaction is gated whenever `auto_compact_suppressed` is not [`SUPPRESS_NONE`].
pub(crate) const SUPPRESS_NONE: u8 = 0;
/// Resolvable failure (`other`): suppressed for the current turn, then cleared at the next turn start so compaction self-heals once the cause clears.
pub(crate) const SUPPRESS_TURN: u8 = 1;
/// Fatal failure (size/schema) retrying can never fix: survives turn boundaries.
/// Cleared only when the context budget changes: a successful compaction, a rewind (context shrank), or a model switch (a larger window may now fit).
pub(crate) const SUPPRESS_STICKY: u8 = 2;
/// Compact-and-resubmit recoveries allowed in a row for context-overflow errors before the failure is surfaced.
/// A request that still overflows after this many compactions cannot be fixed by compacting again.
pub(crate) const MAX_CONSECUTIVE_OVERFLOW_COMPACTIONS: u32 = 3;
/// Credit block: suppress until a model `200` (credits aren't client-observable).
/// Survives turns; context changes can't fix it.
/// Token refresh must not clear this.
pub(crate) const SUPPRESS_UNTIL_SUCCESS: u8 = 3;
/// Auth-expired auto-compact: suppress until login/token refresh, not until 200.
/// Waiting for a sample deadlocks when context is already over the window.
pub(crate) const SUPPRESS_AUTH: u8 = 4;
/// An `agent` hook's child never compacts: each compaction is a model call the hook's owner did not ask for.
/// Nothing clears it: the child has one turn on one model.
pub(crate) const SUPPRESS_ALWAYS: u8 = 6;

#[derive(Clone, Debug)]
pub(crate) struct PreviousModelInfo {
    pub model_slug: String,
    pub context_window: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CompactionKey {
    pub(super) catalog_key: agent_client_protocol::ModelId,
    pub(super) model: String,
    pub(super) base_url: String,
    pub(super) effort: Option<fuigo_sampling_types::ReasoningEffort>,
    pub(super) window: u64,
    pub(super) threshold: u8,
    pub(super) source: crate::session::AutoCompactThreshold,
}

/// Cached result of an **async** (background / prefire) pass-1 sample for two-pass compaction.
/// Held on the session actor between the background pass-1 and the synchronous pass-2 apply at compaction time.
#[derive(Clone, Debug)]
pub(crate) struct AsyncCompactionCache {
    /// The NOTE₁ text a successor assistant can use (extracted `<summary>` or full pass-1 output).
    pub note1: String,
    /// Number of leading conversation items pass-1 summarized (the prefix boundary in the LIVE conversation as of pass-1 time).
    /// The pass-2 tail is `conversation[prefix_len..]`.
    pub prefix_len: usize,
    /// Fingerprint of `conversation[..prefix_len]` at pass-1 time.
    /// Pass-2 only applies NOTE₁ when the current conversation still has this exact prefix.
    pub fingerprint: u64,
    /// Use NOTE₁ only under the settings that produced it.
    pub(super) settings: CompactionKey,
    /// Wall time pass-1 took (ms): latency that ran off the critical path when prefire finished before compact.
    /// Not counted in telemetry TTFT unless the user waited on an in-flight pass-1.
    pub pass1_latency_ms: u64,
}

/// Holder count (not a bool): prefire and compact can overlap.
/// The first `enter` installs a token; nested enters reuse it; `in_flight` stays true until the last scope drops.
/// A normal turn stop is a no-op when idle.
#[derive(Default)]
pub(crate) struct CompactCancelGate {
    token: RefCell<tokio_util::sync::CancellationToken>,
    holders: AtomicUsize,
    foreground_auto: Cell<usize>,
    /// Bumped by [`Self::abandon`]: scopes of an older generation no longer count as holders.
    generation: Cell<u64>,
}

/// Decrements the holder count when a compact/prefire scope ends.
pub(crate) struct CompactCancelScope<'a> {
    gate: &'a CompactCancelGate,
    generation: u64,
    foreground_auto: bool,
}

impl Drop for CompactCancelScope<'_> {
    fn drop(&mut self) {
        if self.generation == self.gate.generation.get() {
            if self.foreground_auto {
                let count = &self.gate.foreground_auto;
                count.set(count.get() - 1);
            }
            self.gate.end();
        }
    }
}

impl CompactCancelGate {
    /// Start or join a compact/prefire scope.
    /// Nested callers share one token, including a token already cancelled by stop, so overlapping prefire and compact both observe the same abort.
    /// A later independent enter after holders drain installs a fresh token.
    pub(crate) fn enter(&self) -> (tokio_util::sync::CancellationToken, CompactCancelScope<'_>) {
        let prev = self.holders.fetch_add(1, Ordering::AcqRel);
        let token = if prev == 0 {
            let token = tokio_util::sync::CancellationToken::new();
            self.token.replace(token.clone());
            token
        } else {
            self.token.borrow().clone()
        };
        let scope = CompactCancelScope {
            gate: self,
            generation: self.generation.get(),
            foreground_auto: false,
        };
        (token, scope)
    }

    pub(crate) fn enter_auto(&self, idle: bool) -> CompactCancelScope<'_> {
        let (_, mut scope) = self.enter();
        if !idle {
            self.foreground_auto.set(self.foreground_auto.get() + 1);
            scope.foreground_auto = true;
        }
        scope
    }

    pub(crate) fn foreground_auto_active(&self) -> bool {
        self.foreground_auto.get() > 0
    }

    fn end(&self) {
        self.holders.fetch_sub(1, Ordering::AcqRel);
    }

    pub(crate) fn request_cancel(&self) {
        if self.holders.load(Ordering::Acquire) > 0 {
            self.token.borrow().cancel();
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.holders.load(Ordering::Acquire) > 0 && self.token.borrow().is_cancelled()
    }

    /// A compaction or a pass-1 holds a scope.
    pub(crate) fn is_held(&self) -> bool {
        self.holders.load(Ordering::Acquire) > 0
    }

    /// Leaves the current scopes behind, cancelled, when their holder does not unwind in time: the next `enter` starts
    /// a fresh scope with a fresh token, and the old scopes no longer count when they drop.
    pub(crate) fn abandon(&self) {
        self.token.borrow().cancel();
        self.generation.set(self.generation.get().wrapping_add(1));
        self.foreground_auto.set(0);
        self.holders.store(0, Ordering::Release);
    }
}

/// `SessionActor` is `!Send` and single-threaded; the `AtomicBool` is only used for its ergonomic `compare_exchange` (no cross-thread sharing).
/// The `RefCell`s need no locking (the `JoinHandle` is from `spawn_local`, so it is local to this LocalSet and never crosses threads).
#[derive(Default)]
pub(crate) struct PrefireState {
    /// Set while a background pass-1 sample is running, so the per-turn trigger never spawns a second concurrent job.
    in_flight: AtomicBool,
    cache: RefCell<Option<AsyncCompactionCache>>,
    /// Pass-2 awaits this when compaction fires before prefire finished, so a still-running pass-1 is used rather than discarded for a single-pass.
    handle: RefCell<Option<tokio::task::JoinHandle<()>>>,
}

impl PrefireState {
    /// Try to claim the single in-flight slot.
    /// Returns `true` iff this caller won the race and should spawn pass-1 (the caller must later call [`Self::finish`]).
    pub(crate) fn try_begin(&self) -> bool {
        self.in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    /// Release the in-flight slot (call exactly once after a `try_begin` win).
    pub(crate) fn finish(&self) {
        self.in_flight.store(false, Ordering::Release);
    }

    pub(crate) fn is_in_flight(&self) -> bool {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Stash the spawned pass-1 task handle so pass-2 can await it if it is still running when compaction fires.
    pub(crate) fn set_handle(&self, handle: tokio::task::JoinHandle<()>) {
        self.handle.replace(Some(handle));
    }

    /// Take the pass-1 task handle, if any, so the caller can await completion before reading the cache.
    pub(crate) fn take_handle(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.handle.borrow_mut().take()
    }

    pub(crate) fn store(&self, cache: AsyncCompactionCache) {
        self.cache.replace(Some(cache));
    }

    pub(crate) fn take(&self) -> Option<AsyncCompactionCache> {
        self.cache.borrow_mut().take()
    }

    /// Drop any cached async pass-1 result (invalidation: model switch, rewind, apply, edits).
    pub(crate) fn clear(&self) {
        self.cache.replace(None);
    }

    pub(crate) fn has_cache(&self) -> bool {
        self.cache.borrow().is_some()
    }
}

pub(crate) struct CompactionConfig {
    /// Context window usage percentage (0-100) at which auto-compact triggers.
    /// `Cell` so the value can be re-resolved at model-switch time without holding `&mut self` on the actor.
    pub threshold_percent: Cell<u8>,
    /// Resolve the effective threshold again when the sampling window changes.
    pub threshold_source: RefCell<crate::session::AutoCompactThreshold>,
    /// Debug: when set, next auto-compact check triggers unconditionally.
    pub force_compact: Arc<AtomicBool>,
    /// Auto-compaction suppression state (`SUPPRESS_*`) after a deterministic failure; the gates early-return unless `SUPPRESS_NONE`.
    /// Manual `/compact` ignores it.
    pub auto_compact_suppressed: AtomicU8,
    /// Compact-and-resubmit recoveries run for context-overflow errors since the last response that succeeded (or the turn start).
    /// Bounded by [`MAX_CONSECUTIVE_OVERFLOW_COMPACTIONS`] so a request that still overflows after compaction cannot refill forever.
    pub overflow_compactions_since_response: Cell<u32>,
    /// An ineffective result suppresses retries at this size and under these settings.
    pub(super) ineffective: RefCell<Option<(CompactionKey, u64)>>,
    /// The size refusal's settings and the unread message text it could not fit: it holds until either changes.
    pub(super) size_refused: RefCell<Option<(CompactionKey, u64)>>,
    /// What the running prompt's answer was made without, as `leftOut` in its result names it.
    pub(super) left_out: RefCell<std::collections::BTreeSet<&'static str>>,
    /// The request bytes the last compaction left, when still over the size threshold, and the settings it ran under.
    pub(super) size_floor: RefCell<Option<(CompactionKey, u64)>>,
    /// Locks the context window when `FUIGO_DEBUG_CONTEXT_WINDOW` is set.
    pub context_window_override: Option<std::num::NonZeroU64>,
    /// Shared with `SessionHandle::context_window_selection`.
    pub context_window_selection: Arc<AtomicU64>,
    pub count: AtomicU64,
    /// Set at turn end; consumed at next turn start for model-switch compaction.
    /// `Cell` because `SessionActor` is `!Send`.
    pub previous_model: Cell<Option<PreviousModelInfo>>,
    /// The resolved mode; `Segments` carries its detail level inline.
    pub compaction_mode: fuigo_chat_state::CompactionMode,
    /// When `true`, feed the summarizer the verbatim conversation instead of the lossy rewrite (the retry loop may still fall back).
    pub verbatim_input: bool,
    pub tool_choice: crate::util::config::CompactionToolChoice,
    pub prefire: PrefireState,
    /// Sticky once a forked session releases its inherited prefix under compaction pressure (see `run_compact_inner`), so it stops re-pinning it.
    pub prefix_released: AtomicBool,
    /// The last answered turn request: its model, the estimate of what was sent and the provider's count of it.
    /// `None` until the first answer in this process, and again after a model or effort change, a rewind or a restore.
    pub density: RefCell<Option<(String, u64, u64)>>,
    /// Flux cuts this session's requests and the user set no threshold; kept by `SessionActor::flux_trims`.
    pub flux_cap: Cell<bool>,
    /// The user was told that a summary leaves out the oldest part of this session.
    pub cut_notice: Cell<bool>,
    /// User/stop cancel for the current compact generation.
    pub cancel: CompactCancelGate,
    /// Idle compaction's per-session state (`compaction_idle.rs`).
    pub(crate) idle: IdleCompactState,
}

/// Per-session state of idle compaction.
#[derive(Default)]
pub(crate) struct IdleCompactState {
    /// A failed idle attempt turns idle compaction off until the session ends, so a broken route never respends.
    pub(crate) disabled_for_session: Cell<bool>,
    /// The idle apply (pass-2) is running: a turn start cancels it through [`CompactionConfig::cancel`].
    pub(crate) applying: Cell<bool>,
    /// Woken when a running apply has ended, so a turn start can wait for its cancelled scope to drop.
    pub(crate) unwound: tokio::sync::Notify,
    /// The running attempt's own token, cancelled by a turn start, a manual `/compact` or the session's close. It
    /// guards the apply's model call and commit even after the shared scope was abandoned.
    pub(crate) token: RefCell<Option<tokio_util::sync::CancellationToken>>,
    /// Bumped by every turn start and manual `/compact`: an attempt that sees it move between its steps stops.
    pub(crate) interruptions: Cell<u64>,
    /// The session is closing: no attempt starts any more.
    pub(crate) closed: Cell<bool>,
    /// The running attempt's [`Self::interruptions`] when it began.
    pub(crate) attempt_interruptions: Cell<u64>,
    /// User actions that rewrite the history outside a turn (a model, mode or agent change) and are running now: no
    /// idle step runs while one does.
    pub(crate) user_holds: Cell<usize>,
    /// Why the running attempt stopped without failing: the history moved on under it (a stale commit, or a cached
    /// NOTE₁ that no longer matches), or a step check refused its next model call or its commit.
    pub(crate) skip: Cell<Option<&'static str>>,
    /// Tests hold the apply here, after its last check and before its commit, to stand for an await that ignores the
    /// token: it reports reaching the point, then waits for the release.
    /// The same, at the entry of the idle attempt's sampler setup (before its park and token waits).
    #[cfg(test)]
    pub(crate) hold_before_sampler: RefCell<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    /// Tests hold a rewind here, between the snapshot it planned from and its write.
    #[cfg(test)]
    pub(crate) hold_rewind_before_write: RefCell<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    pub(crate) hold_before_commit: RefCell<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}

impl CompactionConfig {
    /// The threshold in force: the resolved one, at most 75% where Flux cuts. Read this, not `threshold_percent`.
    pub(crate) fn threshold(&self) -> u8 {
        let resolved = self.threshold_percent.get();
        let latest = crate::util::config::FLUX_AUTO_COMPACT_THRESHOLD_PERCENT;
        if self.flux_cap.get() {
            resolved.min(latest)
        } else {
            resolved
        }
    }

    /// Whether AUTO compaction is suppressed. The single gate shared by every
    /// automatic trigger so a doomed compact request can't re-fire on a
    /// sibling path; manual `/compact` stays exempt.
    pub(crate) fn is_suppressed(&self) -> bool {
        self.auto_compact_suppressed.load(Ordering::Relaxed) != SUPPRESS_NONE
    }
}

#[cfg(test)]
mod prefire_state_tests {
    use super::*;

    fn dummy_cache() -> AsyncCompactionCache {
        AsyncCompactionCache {
            note1: "NOTE1".to_string(),
            prefix_len: 3,
            fingerprint: 42,
            settings: CompactionKey {
                catalog_key: agent_client_protocol::ModelId::new("fuigo"),
                model: "fuigo".into(),
                base_url: String::new(),
                effort: None,
                window: 100_000,
                threshold: 85,
                source: 85.into(),
            },
            pass1_latency_ms: 5,
        }
    }

    /// Pass-2 must be able to await a still-running pass-1 and then read its cache.
    /// An in-flight prefire is waited for, not discarded for a full single-pass.
    #[tokio::test]
    async fn take_handle_awaits_in_flight_pass1_then_cache_is_available() {
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let state = std::rc::Rc::new(PrefireState::default());
                let worker = std::rc::Rc::clone(&state);
                // Background pass-1 that stores its cache only after yielding, so the cache is absent at the moment pass-2 starts
                let handle = tokio::task::spawn_local(async move {
                    tokio::task::yield_now().await;
                    worker.store(dummy_cache());
                    worker.finish();
                });
                state.set_handle(handle);

                assert!(!state.has_cache(), "cache absent before pass-1 completes");

                if let Some(h) = state.take_handle() {
                    let _ = h.await;
                }

                assert!(state.has_cache(), "cache present after awaiting pass-1");
                assert_eq!(state.take().unwrap().note1, "NOTE1");
                assert!(state.take_handle().is_none(), "handle consumed once taken");
            })
            .await;
    }

    /// Pass-2 falls straight through to the single-pass path via the `take()?` that follows in the caller.
    #[tokio::test]
    async fn take_handle_is_none_without_a_spawned_pass1() {
        let state = PrefireState::default();
        assert!(state.take_handle().is_none());
        assert!(state.take().is_none());
    }
}

#[cfg(test)]
mod compact_cancel_gate_tests {
    use super::*;

    #[test]
    fn request_cancel_trips_shared_token() {
        let gate = CompactCancelGate::default();
        let (token, _scope) = gate.enter();
        assert!(!token.is_cancelled());
        gate.request_cancel();
        assert!(token.is_cancelled());
        assert!(gate.is_cancelled());
    }

    #[test]
    fn request_cancel_is_noop_when_idle() {
        let gate = CompactCancelGate::default();
        gate.request_cancel();
        let (token, _scope) = gate.enter();
        assert!(!token.is_cancelled());
        assert!(!gate.is_cancelled());
    }

    #[test]
    fn nested_enter_keeps_in_flight_after_inner_drop() {
        let gate = CompactCancelGate::default();
        let (outer_tok, outer) = gate.enter();
        let (inner_tok, inner) = gate.enter();
        gate.request_cancel();
        assert!(outer_tok.is_cancelled());
        assert!(inner_tok.is_cancelled());
        drop(inner);
        assert!(gate.is_cancelled());
        drop(outer);
        assert!(!gate.is_cancelled());
        let (next, _scope) = gate.enter();
        assert!(!next.is_cancelled());
    }

    #[test]
    fn join_while_cancelled_reuses_cancelled_token() {
        let gate = CompactCancelGate::default();
        let (_outer, outer) = gate.enter();
        gate.request_cancel();
        let (joined, joined_scope) = gate.enter();
        assert!(
            joined.is_cancelled(),
            "nested enter during stop must keep sharing the cancelled token"
        );
        drop(joined_scope);
        drop(outer);
        let (next, _scope) = gate.enter();
        assert!(
            !next.is_cancelled(),
            "fresh enter after scopes drain must not inherit the prior stop"
        );
    }
}
