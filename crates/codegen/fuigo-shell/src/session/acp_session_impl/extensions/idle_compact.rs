use std::rc::Rc;
use std::time::Duration;

use fuigo_agent_lifecycle::LocalExtensionRegistryBuilder;
use fuigo_agent_lifecycle::{LocalSessionLifecycleContributor, LocalTurnLifecycleContributor};
use fuigo_agent_lifecycle::{
    SessionIdleInput, TurnAbortInput, TurnDoneInput, TurnErrorInput, TurnStartInput,
};

use super::super::*;
use super::IdleCompactionHost;

/// The shortest common prompt-cache lifetime: before it the uncompacted history may still be cheap to resend.
const DEFAULT_IDLE_COMPACT_DELAY: Duration = Duration::from_secs(300);

/// `FUIGO_IDLE_COMPACT_DELAY_MS` overrides the delay (tests).
fn idle_compact_delay() -> Duration {
    resolve_idle_compact_delay(std::env::var("FUIGO_IDLE_COMPACT_DELAY_MS").ok())
}

/// Split from [`idle_compact_delay`] so the env parsing is testable without touching the process env.
fn resolve_idle_compact_delay(raw: Option<String>) -> Duration {
    raw.and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_IDLE_COMPACT_DELAY)
}

/// Compacts a large history once the session has stayed idle for the delay (C2, W-COMPACT-01).
/// One attempt per idle period: a new attempt needs a turn to have ended since the last one.
struct IdleCompactExtension {
    host: Rc<dyn IdleCompactionHost>,
    /// Only sleeps, then hands the work to the host's own task: cancelling it never stops a history write halfway.
    timer: TaskSlot<()>,
    delay: Duration,
    has_ended_turn_since_last_attempt: Rc<std::cell::Cell<bool>>,
}

#[async_trait::async_trait(?Send)]
impl LocalTurnLifecycleContributor for IdleCompactExtension {
    async fn on_turn_start(&self, _input: &TurnStartInput) {
        self.timer.cancel();
        self.host.cancel_idle_apply().await;
    }

    async fn on_turn_done(&self, _input: &TurnDoneInput) {
        self.has_ended_turn_since_last_attempt.set(true);
    }

    async fn on_turn_abort(&self, _input: &TurnAbortInput) {
        self.has_ended_turn_since_last_attempt.set(true);
    }

    async fn on_turn_error(&self, _input: &TurnErrorInput<'_>) {
        self.has_ended_turn_since_last_attempt.set(true);
    }
}

#[async_trait::async_trait(?Send)]
impl LocalSessionLifecycleContributor for IdleCompactExtension {
    async fn on_session_idle(&self, _input: &SessionIdleInput) {
        if !self.has_ended_turn_since_last_attempt.get() || !self.host.idle_compaction_allowed() {
            return;
        }
        let host = Rc::clone(&self.host);
        let ended = Rc::clone(&self.has_ended_turn_since_last_attempt);
        let delay = self.delay;
        let handle = tokio::task::spawn_local(async move {
            tokio::time::sleep(delay).await;
            ended.set(false);
            host.start_idle_compaction();
        });
        self.timer.arm(handle);
    }
}

pub(super) fn install(
    builder: &mut LocalExtensionRegistryBuilder,
    host: Rc<dyn IdleCompactionHost>,
) {
    install_with_delay(builder, host, idle_compact_delay());
}

pub(super) fn install_with_delay(
    builder: &mut LocalExtensionRegistryBuilder,
    host: Rc<dyn IdleCompactionHost>,
    delay: Duration,
) {
    let extension = Rc::new(IdleCompactExtension {
        host,
        timer: TaskSlot::new(),
        delay,
        has_ended_turn_since_last_attempt: Rc::new(std::cell::Cell::new(false)),
    });
    builder.turn_lifecycle_contributor(extension.clone());
    builder.session_lifecycle_contributor(extension);
}

#[cfg(test)]
mod idle_compact_extension_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[derive(Default)]
    struct RecordingHost {
        disallowed: Cell<bool>,
        calls: RefCell<Vec<&'static str>>,
    }

    #[async_trait::async_trait(?Send)]
    impl IdleCompactionHost for RecordingHost {
        fn idle_compaction_allowed(&self) -> bool {
            !self.disallowed.get()
        }
        fn start_idle_compaction(&self) {
            self.calls.borrow_mut().push("start");
        }
        async fn cancel_idle_apply(&self) {
            self.calls.borrow_mut().push("cancel");
        }
    }

    fn extension(host: &Rc<RecordingHost>) -> Rc<IdleCompactExtension> {
        Rc::new(IdleCompactExtension {
            host: Rc::clone(host) as Rc<dyn IdleCompactionHost>,
            timer: TaskSlot::new(),
            delay: DEFAULT_IDLE_COMPACT_DELAY,
            has_ended_turn_since_last_attempt: Rc::new(Cell::new(false)),
        })
    }

    async fn settle() {
        tokio::time::sleep(DEFAULT_IDLE_COMPACT_DELAY + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }

    fn starts(host: &RecordingHost) -> usize {
        host.calls
            .borrow()
            .iter()
            .filter(|c| **c == "start")
            .count()
    }

    #[test]
    fn delay_defaults_to_five_minutes_and_reads_millis() {
        assert_eq!(resolve_idle_compact_delay(None), Duration::from_secs(300));
        assert_eq!(
            resolve_idle_compact_delay(Some("40".into())),
            Duration::from_millis(40)
        );
        assert_eq!(
            resolve_idle_compact_delay(Some("soon".into())),
            DEFAULT_IDLE_COMPACT_DELAY
        );
    }

    /// The timer is cancelled by a turn start, which also asks the host to cancel a running apply.
    #[tokio::test(start_paused = true)]
    async fn turn_start_cancels_the_timer_and_a_running_apply() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let host = Rc::new(RecordingHost::default());
                let ext = extension(&host);
                ext.on_turn_done(&TurnDoneInput).await;
                ext.on_session_idle(&SessionIdleInput).await;
                ext.on_turn_start(&TurnStartInput::new(false)).await;
                settle().await;
                assert_eq!(host.calls.borrow().as_slice(), ["cancel"]);
            })
            .await;
    }

    /// `one_attempt_per_idle_period_until_a_turn_ends`, extension side: settling idle again without a turn ending
    /// arms nothing; a turn ending earns the next attempt.
    #[tokio::test(start_paused = true)]
    async fn one_attempt_per_idle_period_until_a_turn_ends() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let host = Rc::new(RecordingHost::default());
                let ext = extension(&host);
                ext.on_session_idle(&SessionIdleInput).await;
                settle().await;
                assert_eq!(starts(&host), 0, "no turn ended yet");
                ext.on_turn_abort(&TurnAbortInput::new(
                    fuigo_agent_lifecycle::TurnAbortReason::Interrupted,
                ))
                .await;
                ext.on_session_idle(&SessionIdleInput).await;
                settle().await;
                assert_eq!(starts(&host), 1);
                ext.on_session_idle(&SessionIdleInput).await;
                settle().await;
                assert_eq!(starts(&host), 1, "same idle period");
                ext.on_turn_error(&TurnErrorInput { message: "boom" }).await;
                ext.on_session_idle(&SessionIdleInput).await;
                settle().await;
                assert_eq!(starts(&host), 2);
            })
            .await;
    }

    /// A session where idle compaction is off (feature, failure, headless, subagent) never arms the timer.
    #[tokio::test(start_paused = true)]
    async fn a_disallowed_session_never_arms() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let host = Rc::new(RecordingHost::default());
                host.disallowed.set(true);
                let ext = extension(&host);
                ext.on_turn_done(&TurnDoneInput).await;
                ext.on_session_idle(&SessionIdleInput).await;
                settle().await;
                assert!(host.calls.borrow().is_empty());
            })
            .await;
    }
}
