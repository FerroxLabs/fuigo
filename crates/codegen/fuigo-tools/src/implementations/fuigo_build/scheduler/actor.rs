use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::implementations::fuigo_build::task::types::{
    LoopUnitState, RunKind, RunRef, SessionIdResource, SubagentEvent, SubagentEventSender,
    SubagentLoopUnitActiveRequest, SubagentOwner, SubagentQueryRequest, SubagentRequest,
    SubagentRuntimeOverrides, SubagentSnapshotStatus, SubagentSpawnRequest,
};
use crate::notification::types::ToolNotificationHandle;
use crate::notification::{
    DurableNotificationTargets, ScheduledTaskCreated, ScheduledTaskFired, ScheduledTaskRemoved,
    ScheduledTaskRemovedReason,
};
use crate::reminders::{
    ScheduledWakeupTools, child_poll, format_loop_iteration_prompt_with_tools, schedule_tool_names,
};
use crate::types::resources::{NativeToolClientNames, SharedResources, State};
use crate::types::template_renderer::TemplateRenderer;
use crate::types::tool::ToolKind;

use super::types::{
    FileFires, FileRun, FoldReply, FoldTxn, FoldedFire, LOOP_COMPLETION_OUTPUT_CAP,
    LOOP_FRESH_CHAIN_EVERY, ScheduledTask, SchedulerClock, SchedulerCommand, SchedulerError,
    SchedulerPaused, SchedulerSnapshot, SchedulerState, SchedulerVersion, UntrustedSkips,
};

const MAX_SCHEDULED_TASKS: usize = 50;

/// A file run that never reports its end ignores its task's changes at most this long.
const FILE_RUN_MUTE_BOUND: chrono::TimeDelta = chrono::TimeDelta::minutes(30);
/// Changes reported this soon after a file run ended are still the run's own (watcher latency): they do not fire, but
/// ride along with the task's next fire.
const FILE_RUN_END_GRACE: chrono::TimeDelta = chrono::TimeDelta::seconds(5);
/// How long a change waits for the coordinator to say whether the task's background child still runs.
const FILE_RUN_QUERY_WAIT: Duration = Duration::from_secs(2);
/// How long a coordinator that gave no answer is not asked again; the run's bound still ends the wait.
const FILE_RUN_UNKNOWN_HOLD: chrono::TimeDelta = chrono::TimeDelta::seconds(5);
/// How often a one-off skipped in an untrusted folder checks whether the folder is trusted now.
const UNTRUSTED_RECHECK: chrono::TimeDelta = chrono::TimeDelta::minutes(1);

/// A one-off whose timed fire was skipped in an untrusted folder: not selected again until the folder is trusted.
fn held_one_off(skips: &HashSet<String>, task: &ScheduledTask) -> bool {
    !task.recurring && skips.contains(&task.id)
}

enum OwnRun {
    /// No run of the task is queued or running: the change counts.
    None,
    /// The task's own run is queued or running: the change is its own and ignored.
    Running,
    /// The task's run ended inside its grace: the change may be its own late write, so it does not fire; it is held
    /// for the task's next fire.
    Tail,
    /// A background child of the task may still run: ask the coordinator.
    Ask,
}

/// Whether a change to a file task's patterns may be its own run's; drops a run past its bound or grace.
fn own_run(runs: &mut HashMap<String, FileRun>, task_id: &str, now: DateTime<Utc>) -> OwnRun {
    let Some(run) = runs.get(task_id) else {
        return OwnRun::None;
    };
    let over = now - run.started >= FILE_RUN_MUTE_BOUND
        || run
            .ended
            .is_some_and(|ended| now - ended >= FILE_RUN_END_GRACE);
    if over {
        runs.remove(task_id);
        OwnRun::None
    } else if run.ended.is_some() {
        OwnRun::Tail
    } else if run.background && run.unknown_until.is_none_or(|until| now >= until) {
        OwnRun::Ask
    } else {
        OwnRun::Running
    }
}

/// Holds changes made inside a run's end grace, or while its child still runs, for the task's next fire; they never fire
/// by themselves.
fn hold_tail(tail: &mut HashMap<String, Vec<String>>, task_id: String, changed: Vec<String>) {
    tracing::info!(task_id = %task_id, files = changed.len(), "File change held for the task's next fire: its own run may have made it");
    let held = tail.entry(task_id).or_default();
    *held = super::files::merge_changed(std::mem::take(held), changed);
}

/// When a file task's minute since its last fire closes; a task that never fired has no minute open.
fn file_window_closes(task: &ScheduledTask) -> DateTime<Utc> {
    task.last_fired_at.map_or(DateTime::<Utc>::MIN_UTC, |last| {
        last + chrono::Duration::minutes(1)
    })
}
const DURABILITY_BARRIER_TIMEOUT: Duration = Duration::from_secs(30);
const FIRE_ADMISSIONS_PER_STATE_FILE: usize = 64;

/// Recent fire instances `(task_id, due_at)` per scheduler state file. Two schedulers over one file (the rebuilt and
/// the replaced toolset during a zero-turn model switch) each hold their own copy of it; the first to admit an
/// instance fires it.
pub(crate) type FireAdmissions = HashMap<PathBuf, VecDeque<(String, DateTime<Utc>)>>;
pub(crate) static FIRE_ADMISSIONS: LazyLock<parking_lot::Mutex<FireAdmissions>> =
    LazyLock::new(Default::default);

/// One background loop-fire decision at a time per scheduler state file. The holder asks the coordinator whether the
/// task already has a live or queued child, admits, and sends its spawn before releasing, so the next scheduler's
/// query (on the same coordinator channel) is ordered after that spawn and sees it.
pub(crate) type LoopFireGates = HashMap<PathBuf, std::sync::Arc<tokio::sync::Mutex<()>>>;
pub(crate) static LOOP_FIRE_GATES: LazyLock<parking_lot::Mutex<LoopFireGates>> =
    LazyLock::new(Default::default);

/// Live toolsets per scheduler state file, and the token the loop spawns their schedulers accept hang off.
type StateFileScopes = HashMap<PathBuf, (usize, CancellationToken)>;
static STATE_FILE_SCOPES: LazyLock<parking_lot::Mutex<StateFileScopes>> =
    LazyLock::new(Default::default);

/// Held by each toolset whose scheduler persists to a state file. A replacement toolset is built before the replaced
/// one drops, so a loop spawn the replaced scheduler accepted (queued at the concurrent limit, or running) is not
/// cancelled by the switch. When the last toolset over the file drops (session shutdown) those spawns are cancelled
/// and the file's fire admissions are forgotten. An explicit Stop still cancels the spawn through the coordinator.
pub(crate) struct SchedulerScope {
    path: PathBuf,
    loop_spawns: CancellationToken,
}

impl SchedulerScope {
    pub(crate) fn register(path: &std::path::Path) -> Self {
        let mut scopes = STATE_FILE_SCOPES.lock();
        let (live, token) = scopes.entry(path.to_path_buf()).or_default();
        *live += 1;
        LOOP_FIRE_GATES
            .lock()
            .entry(path.to_path_buf())
            .or_default();
        Self {
            path: path.to_path_buf(),
            loop_spawns: token.clone(),
        }
    }

    /// The parent token for loop spawns this toolset's scheduler accepts.
    pub(crate) fn loop_spawns(&self) -> CancellationToken {
        self.loop_spawns.clone()
    }
}

impl Drop for SchedulerScope {
    fn drop(&mut self) {
        let last = {
            let mut scopes = STATE_FILE_SCOPES.lock();
            match scopes.get_mut(&self.path) {
                Some((live, _)) if *live > 1 => {
                    *live -= 1;
                    false
                }
                Some(_) => {
                    scopes.remove(&self.path);
                    // Removed under the scopes lock (order: scopes, admissions, gates), so a fire's commit
                    // (`admit_fire`) and gate lookup either precede this and are removed with the scope, or see no
                    // scope.
                    FIRE_ADMISSIONS.lock().remove(&self.path);
                    LOOP_FIRE_GATES.lock().remove(&self.path);
                    true
                }
                None => false,
            }
        };
        if last {
            self.loop_spawns.cancel();
        }
    }
}

enum LoopFireOutcome {
    Spawned(String),
    Foreground,
    Skipped,
    /// Another scheduler over the same state file already admitted this fire instance.
    Duplicate,
    /// The scheduler was shut down before the fire committed (or its spawn send failed at shutdown): nothing is spawned
    /// or published. The cadence advance stands, as in 1.0.38.
    Dead,
}

/// The result of a fire's commit (`SchedulerActor::admit_fire`).
enum Admission {
    Admitted,
    /// Another scheduler over the same state file already admitted this fire instance.
    Duplicate,
    /// Cancelled, or persisting to a state file with no live scope.
    Dead,
}

enum ExpiryPersistenceOutcome {
    Committed,
    NotCommitted(std::io::Error),
    Unknown(SchedulerError),
}

pub(crate) struct PendingDurableRemoval {
    task_id: String,
    reservation: super::types::SchedulerReservation,
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let head: String = s.chars().take(max_chars).collect();
    format!("{head}\u{2026}")
}

fn task_created_payload(task: &ScheduledTask, version: SchedulerVersion) -> ScheduledTaskCreated {
    ScheduledTaskCreated {
        task_id: task.id.clone(),
        prompt: task.prompt.clone(),
        human_schedule: task.human_schedule(),
        next_fire_at: task.next_fire_at().map(|next| next.to_rfc3339()),
        paused: task.paused,
        warnings: Vec::new(),
        generation: version.generation(),
        revision: version.revision(),
    }
}

fn task_removed_payload(
    task_id: String,
    reason: ScheduledTaskRemovedReason,
    version: SchedulerVersion,
) -> ScheduledTaskRemoved {
    ScheduledTaskRemoved {
        task_id,
        reason,
        generation: version.generation(),
        revision: version.revision(),
    }
}

fn log_rollover(
    transition: &'static str,
    task_id: Option<&str>,
    rollover: Option<super::types::GenerationRollover>,
) {
    let Some(rollover) = rollover else {
        return;
    };
    if let Some(task_id) = task_id {
        tracing::error!(
            transition,
            task_id,
            old_generation = %rollover.old_generation,
            new_generation = %rollover.new_generation,
            "Scheduler generation rotated after revision exhaustion"
        );
    } else {
        tracing::error!(
            transition,
            old_generation = %rollover.old_generation,
            new_generation = %rollover.new_generation,
            "Scheduler generation rotated after revision exhaustion"
        );
    }
}

pub struct SchedulerActor {
    pub(crate) resources: SharedResources,
    pub(crate) resources_persistence: std::sync::Arc<crate::persistence::ResourcesPersistence>,
    pub(crate) notification_handle: ToolNotificationHandle,
    pub(crate) cmd_rx: mpsc::UnboundedReceiver<SchedulerCommand>,
    pub(crate) cancel_token: CancellationToken,
    pub(crate) clock: SchedulerClock,
    pub(crate) pending_removal: Option<PendingDurableRemoval>,
    pub(crate) blocked_expiries: HashSet<String>,
    /// From the toolset's [`SchedulerScope`]; `None` (a scheduler that persists nothing) keeps loop spawns on a child
    /// of `cancel_token`, as in 1.0.38.
    pub(crate) loop_spawn_cancel: Option<CancellationToken>,
}

impl SchedulerActor {
    /// The single commit of a fire: every spawn send and fire notification comes after it, and nothing before it
    /// publishes or spawns. Liveness is decided here, under the scopes lock that the last `SchedulerScope`'s drop
    /// holds while it removes the file's admissions, so a fire either commits before shutdown (and its admission goes
    /// with the scope) or is refused as `Dead`; no await between an earlier check and this point can be overtaken.
    /// `Duplicate` when another scheduler over the same state file already admitted the instance. A scheduler that
    /// persists nothing has no scope and is not keyed; only cancellation refuses it.
    fn admit_fire(&self, task_id: &str, due_at: DateTime<Utc>) -> Admission {
        let Some(path) = self.resources_persistence.state_path() else {
            return if self.cancel_token.is_cancelled() {
                Admission::Dead
            } else {
                Admission::Admitted
            };
        };
        let scopes = STATE_FILE_SCOPES.lock();
        if self.cancel_token.is_cancelled() || !scopes.contains_key(path) {
            return Admission::Dead;
        }
        let mut admissions = FIRE_ADMISSIONS.lock();
        let recent = admissions.entry(path.to_path_buf()).or_default();
        if recent
            .iter()
            .any(|(id, due)| id == task_id && *due == due_at)
        {
            return Admission::Duplicate;
        }
        if recent.len() == FIRE_ADMISSIONS_PER_STATE_FILE {
            recent.pop_front();
        }
        recent.push_back((task_id.to_owned(), due_at));
        Admission::Admitted
    }

    /// The actor's resources, or `None` once the scheduler is cancelled, so shutdown never leaves a fire waiting.
    async fn lock_resources_unless_cancelled(
        &self,
    ) -> Option<tokio::sync::MutexGuard<'_, crate::types::resources::Resources>> {
        tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => None,
            resources = self.resources.lock() => Some(resources),
        }
    }

    async fn await_bounded<T, E>(
        &self,
        future: impl std::future::Future<Output = Result<T, E>>,
        map_error: impl FnOnce(E) -> SchedulerError,
    ) -> Result<T, SchedulerError> {
        tokio::select! {
            _ = self.cancel_token.cancelled() => Err(SchedulerError::Cancelled),
            result = tokio::time::timeout(DURABILITY_BARRIER_TIMEOUT, future) => {
                result.map_err(|_| SchedulerError::Timeout)?.map_err(map_error)
            }
        }
    }

    async fn persist_resources(&self) -> Result<(), SchedulerError> {
        let acknowledgement = {
            let resources = self.resources.lock().await;
            self.resources_persistence
                .enqueue_save_and_flush(resources.serialize())
                .map_err(SchedulerError::Persistence)?
        };
        self.await_bounded(
            crate::persistence::ResourcesPersistence::await_save_and_flush(acknowledgement),
            SchedulerError::Persistence,
        )
        .await
    }

    async fn publish_durable_removal(
        &self,
        task_id: String,
        reason: ScheduledTaskRemovedReason,
        version: SchedulerVersion,
    ) -> Result<(), SchedulerError> {
        let acknowledgements = self
            .notification_handle
            .send_scheduled_task_removed_acknowledged(task_removed_payload(
                task_id, reason, version,
            ));
        self.await_bounded(acknowledgements.wait(), SchedulerError::Notification)
            .await
    }

    async fn complete_pending_removal(&mut self) -> Result<bool, SchedulerError> {
        if self.notification_handle.durable_targets() == DurableNotificationTargets::None {
            // Targets are immutable, so retaining the reservation would wedge all later commands.
            let task_id = self
                .pending_removal
                .take()
                .expect("pending durable removal exists")
                .task_id;
            tracing::error!(%task_id, "Durable scheduler removal unavailable");
            return Err(SchedulerError::NoDurableNotificationConsumer);
        }

        self.persist_resources().await?;

        let (task_id, version) = {
            let pending = self
                .pending_removal
                .as_ref()
                .expect("pending durable removal exists");
            (pending.task_id.clone(), pending.reservation.version_at(0))
        };
        self.publish_durable_removal(task_id, ScheduledTaskRemovedReason::Deleted, version)
            .await?;
        let mut pending = self
            .pending_removal
            .take()
            .expect("pending durable removal exists");
        let commit = pending.reservation.commit_next(&mut self.clock);
        log_rollover("durable_removal", Some(&pending.task_id), commit.rollover);
        Ok(true)
    }

    pub async fn run(mut self) {
        self.await_subagent_wiring_for_due_tasks().await;
        self.announce_existing_tasks().await;

        loop {
            let next_fire = self.compute_next_fire_delay().await;

            tokio::select! {
                biased;

                _ = self.cancel_token.cancelled() => {
                    tracing::debug!("SchedulerActor shutting down (cancelled)");
                    break;
                }

                Some(cmd) = self.cmd_rx.recv() => {
                    self.handle_command(cmd).await;
                }

                _ = tokio::time::sleep(next_fire), if self.pending_removal.is_none() => {
                    self.fire_next_task().await;
                }
            }
        }

        let task_ids: Vec<String> = {
            let res = self.resources.lock().await;
            res.get::<State<SchedulerState>>()
                .map(|state| state.tasks.iter().map(|task| task.id.clone()).collect())
                .unwrap_or_default()
        };
        if task_ids.is_empty() {
            return;
        }
        let mut reservation = self.clock.prepare_transition(task_ids.len());
        for task_id in task_ids {
            let commit = reservation.commit_next(&mut self.clock);
            log_rollover("shutdown", None, commit.rollover);
            self.notification_handle
                .send_scheduled_task_removed(task_removed_payload(
                    task_id,
                    ScheduledTaskRemovedReason::Shutdown,
                    commit.version,
                ));
        }
    }

    async fn await_subagent_wiring_for_due_tasks(&self) {
        const STARTUP_WIRING_GRACE: Duration = Duration::from_secs(10);
        const POLL_INTERVAL: Duration = Duration::from_millis(250);
        let deadline = tokio::time::Instant::now() + STARTUP_WIRING_GRACE;
        loop {
            let (needs_wiring, wired) = {
                let res = self.resources.lock().await;
                let enabled = res
                    .get::<crate::types::resources::SchedulerBackgroundLoops>()
                    .is_none_or(|v| v.0);
                let soon = Utc::now() + chrono::Duration::seconds(2);
                let needs_wiring = enabled
                    && res.get::<State<SchedulerState>>().is_some_and(|s| {
                        s.tasks.iter().any(|t| {
                            t.recurring
                                && !t.foreground
                                && t.next_fire_at().is_some_and(|next| next <= soon)
                        })
                    });
                let wired = res.get::<SubagentEventSender>().is_some()
                    && res.get::<SessionIdResource>().is_some();
                (needs_wiring, wired)
            };
            if !needs_wiring || wired || tokio::time::Instant::now() >= deadline {
                return;
            }
            tokio::select! {
                _ = self.cancel_token.cancelled() => return,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }

    async fn compute_next_fire_delay(&self) -> Duration {
        let res = self.resources.lock().await;
        // P189: a paused scheduler sleeps until a command (the resume) wakes it.
        if res
            .get::<SchedulerPaused>()
            .is_some_and(|paused| paused.0.is_some())
        {
            return Duration::MAX;
        }
        let scheduler_state = res.get::<State<SchedulerState>>();
        let trailing = res.get::<FileFires>().map(|fires| &fires.trailing);
        let skips = res.get::<UntrustedSkips>();
        scheduler_state
            .map(|s| {
                s.tasks
                    .iter()
                    .filter(|task| !self.blocked_expiries.contains(&task.id))
                    .flat_map(|task| {
                        // Changes held inside a task's minute wake the actor when the minute closes.
                        let trailing_at = trailing
                            .is_some_and(|trailing| trailing.contains_key(&task.id))
                            .then(|| file_window_closes(task));
                        // A one-off held by an untrusted folder rechecks the trust now and then.
                        let wake = if skips.is_some_and(|s| held_one_off(&s.0, task)) {
                            Some(Utc::now() + UNTRUSTED_RECHECK)
                        } else {
                            task.next_wake_at()
                        };
                        wake.into_iter().chain(trailing_at)
                    })
                    .min()
                    .map(|next| {
                        let now = Utc::now();
                        if next <= now {
                            Duration::ZERO
                        } else {
                            (next - now).to_std().unwrap_or(Duration::ZERO)
                        }
                    })
                    .unwrap_or(Duration::MAX)
            })
            .unwrap_or(Duration::MAX)
    }

    /// Cancelled, or persisting to a state file with no live scope. A scheduler that persists nothing has no scope to
    /// lose and is never dead on that account.
    fn is_dead(&self) -> bool {
        self.cancel_token.is_cancelled()
            || self
                .resources_persistence
                .state_path()
                .is_some_and(|path| !STATE_FILE_SCOPES.lock().contains_key(path))
    }

    pub(crate) async fn fire_next_task(&mut self) {
        if let Some((id, changed)) = self.take_closed_trailing_fire().await {
            self.fire_task(Some(&id), changed).await;
            return;
        }
        self.fire_task(None, Vec::new()).await;
    }

    /// Whether a background child of a file task is still queued or running, or when it ended, as the coordinator
    /// says; `None` when it cannot say (no coordinator, no answer in time).
    async fn background_file_run_state(&self, task_id: &str) -> Option<LoopUnitState> {
        let events = {
            let res = self.resources.lock().await;
            res.get::<SubagentEventSender>().cloned()
        };
        let (respond_to, rx) = tokio::sync::oneshot::channel();
        events?
            .0
            .send(SubagentEvent::LoopUnitActive(
                SubagentLoopUnitActiveRequest {
                    task_id: task_id.to_string(),
                    respond_to,
                },
            ))
            .ok()?;
        tokio::select! {
            biased;
            _ = self.cancel_token.cancelled() => None,
            active = tokio::time::timeout(FILE_RUN_QUERY_WAIT, rx) => active.ok()?.ok(),
        }
    }

    /// The held changes of one file task whose minute has closed, taken out to fire. Changes held for a task that is
    /// gone, paused, expired or no longer a file task are dropped; nothing is taken while the scheduler is paused.
    async fn take_closed_trailing_fire(&self) -> Option<(String, Vec<String>)> {
        let now = Utc::now();
        let mut res = self.resources.lock().await;
        if res
            .get::<SchedulerPaused>()
            .is_some_and(|paused| paused.0.is_some())
        {
            return None;
        }
        let closes: HashMap<String, DateTime<Utc>> = res
            .get::<State<SchedulerState>>()
            .into_iter()
            .flat_map(|state| &state.tasks)
            .filter(|task| {
                !task.paused
                    && !task.on_files.is_empty()
                    && !task.is_expired(now)
                    && !self.blocked_expiries.contains(&task.id)
            })
            .map(|task| (task.id.clone(), file_window_closes(task)))
            .collect();
        let trailing = &mut res.get_or_default::<FileFires>().trailing;
        trailing.retain(|id, _| closes.contains_key(id));
        let id = trailing
            .keys()
            .find(|id| closes[id.as_str()] <= now)?
            .clone();
        trailing.remove_entry(&id)
    }

    async fn fire_task(&mut self, requested_id: Option<&str>, changed_paths: Vec<String>) {
        debug_assert!(self.pending_removal.is_none());
        let now = Utc::now();
        let mut res = self.resources.lock().await;
        // Early exit for a scheduler already dead when this fire took the lock (cancelled, or its last scope dropped).
        // Correctness rests on the commit in `admit_fire`, which every spawn and fire notification comes after.
        if self.is_dead() {
            return;
        }
        if res
            .get::<SchedulerPaused>()
            .is_some_and(|paused| paused.0.is_some())
        {
            return;
        }
        if !changed_paths.is_empty() && !super::files::trusted(&res) {
            return;
        }
        let timers_untrusted = super::files::untrusted_for_timers(&res);
        if !timers_untrusted {
            res.get_or_default::<UntrustedSkips>().0.clear();
        }
        let skips = res.get_or_default::<UntrustedSkips>().0.clone();
        let state = res.get_or_default::<State<SchedulerState>>();
        let idx = state.tasks.iter().position(|task| {
            !self.blocked_expiries.contains(&task.id)
                && requested_id.map_or_else(
                    || {
                        !held_one_off(&skips, task)
                            && task.next_wake_at().is_some_and(|next| next <= now)
                    },
                    |id| task.id == id,
                )
        });

        let Some(idx) = idx else {
            return;
        };

        let task = &state.tasks[idx];
        let task_id = task.id.clone();
        let due_at = if requested_id.is_some() {
            now
        } else {
            task.next_fire_at().unwrap_or(now)
        };
        let file_fire = !task.on_files.is_empty();
        let is_expired = task.recurring && task.is_expired(now);
        let should_remove = !task.recurring;
        let prompt = task.prompt.clone();
        let human_schedule = task.human_schedule();
        let is_durable = task.durable;
        let foreground = task.foreground;
        let last_subagent_id = task.last_subagent_id.clone();
        let iterations_since_fresh = task.iterations_since_fresh;
        let chain_reset_pending = task.chain_reset_pending;
        let transition_count = if is_expired {
            1
        } else if should_remove {
            2
        } else {
            1
        };
        let transition = if is_expired { "expiry" } else { "fire" };

        if is_expired && is_durable {
            if self.notification_handle.durable_targets() == DurableNotificationTargets::None {
                tracing::error!(%task_id, "Durable scheduler expiry unavailable");
                self.blocked_expiries.insert(task_id);
                return;
            }
            let mut reservation = self.clock.prepare_transition(1);
            let expired_task = state.tasks.remove(idx);
            let acknowledgement = self
                .resources_persistence
                .enqueue_save_and_flush(res.serialize());
            drop(res);
            tracing::info!(task_id = %task_id, "Scheduled task expired; removing without firing");

            let persistence = match acknowledgement {
                Ok(acknowledgement) => {
                    let deadline = tokio::time::Instant::now() + DURABILITY_BARRIER_TIMEOUT;
                    tokio::select! {
                        _ = self.cancel_token.cancelled() => {
                            ExpiryPersistenceOutcome::Unknown(SchedulerError::Cancelled)
                        }
                        result = tokio::time::timeout_at(deadline, acknowledgement) => {
                            match result {
                                Ok(Ok(Ok(()))) => ExpiryPersistenceOutcome::Committed,
                                Ok(Ok(Err(error))) => {
                                    ExpiryPersistenceOutcome::NotCommitted(error)
                                }
                                Ok(Err(_)) => ExpiryPersistenceOutcome::Unknown(
                                    SchedulerError::Persistence(std::io::Error::new(
                                        std::io::ErrorKind::BrokenPipe,
                                        "resources persistence writer dropped acknowledgement",
                                    )),
                                ),
                                Err(_) => {
                                    ExpiryPersistenceOutcome::Unknown(SchedulerError::Timeout)
                                }
                            }
                        }
                    }
                }
                Err(error) => ExpiryPersistenceOutcome::NotCommitted(error),
            };
            match persistence {
                ExpiryPersistenceOutcome::Committed => {}
                ExpiryPersistenceOutcome::NotCommitted(error) => {
                    tracing::warn!(
                        %task_id,
                        %error,
                        "Durable scheduler expiry was not persisted"
                    );
                    let mut resources = self.resources.lock().await;
                    resources
                        .get_or_default::<State<SchedulerState>>()
                        .tasks
                        .insert(idx, expired_task);
                    self.blocked_expiries.insert(task_id);
                    return;
                }
                ExpiryPersistenceOutcome::Unknown(error) => {
                    tracing::warn!(
                        %task_id,
                        %error,
                        "Durable scheduler expiry persistence outcome is unknown"
                    );
                    return;
                }
            }

            let version = reservation.version_at(0);
            if let Err(error) = self
                .publish_durable_removal(
                    task_id.clone(),
                    ScheduledTaskRemovedReason::Expired,
                    version,
                )
                .await
            {
                tracing::warn!(
                    %task_id,
                    %error,
                    "Failed to acknowledge durable scheduler expiry"
                );
                return;
            }
            let commit = reservation.commit_next(&mut self.clock);
            log_rollover(transition, Some(&task_id), commit.rollover);
            return;
        }

        // A timed fire in a folder that is not trusted does not run (an explicit run still does). A recurring task's
        // cadence moves on so it is not selected again at once; it stays, and runs again at its next time once the folder
        // is trusted. A one-off stays pending, held by its skip, and runs once when the folder is trusted.
        if requested_id.is_none() && !is_expired && timers_untrusted {
            if state.tasks[idx].recurring {
                state.tasks[idx].last_fired_at = Some(now);
            }
            let mut payload = task_created_payload(&state.tasks[idx], self.clock.snapshot());
            let announce = res
                .get_or_default::<UntrustedSkips>()
                .0
                .insert(task_id.clone());
            self.resources_persistence.save(&res);
            drop(res);
            tracing::info!(task_id = %task_id, "Scheduled task skipped: the folder is not trusted");
            if announce {
                payload.warnings = vec![format!(
                    "Scheduled task \"{}\" ({human_schedule}) was skipped: this folder is not trusted. It runs{} once the folder is trusted.",
                    truncate_chars(prompt.lines().next().unwrap_or(&prompt), 60),
                    if should_remove { "" } else { " again" }
                )];
                self.notification_handle
                    .send_scheduled_task_created(payload);
            }
            return;
        }

        let mut reservation = self.clock.prepare_transition(transition_count);

        if is_expired {
            state.tasks.remove(idx);
            drop(res);
            // Flush the absence before announcing, so a crash in the debounce window cannot
            // resurrect and re-expire the task on restart. Best-effort (non-durable semantics):
            // on failure the removal proceeds with a warn. The re-lock is race-free; only this
            // actor task mutates scheduler state.
            if let Err(error) = self.persist_resources().await {
                tracing::warn!(
                    task_id = %task_id,
                    %error,
                    "Expired task's absence was not persisted; a restart may resurrect and re-expire it"
                );
            }
            tracing::info!(task_id = %task_id, "Scheduled task expired; removing without firing");
            let commit = reservation.commit_next(&mut self.clock);
            log_rollover(transition, Some(&task_id), commit.rollover);
            self.notification_handle
                .send_scheduled_task_removed(task_removed_payload(
                    task_id,
                    ScheduledTaskRemovedReason::Expired,
                    commit.version,
                ));
            return;
        }

        // Advance the cadence before releasing actor state to avoid immediate reselection.
        // A fire later refused at its commit (`Dead`) keeps this advance and removal, as a 1.0.38 fire racing shutdown
        // does: nothing is undone in memory, so a concurrent persistence snapshot and this state always agree.
        let task = &mut state.tasks[idx];
        let previous_fire = task.last_fired_at;
        task.last_fired_at = Some(now);
        let next_fire_at = if task.recurring {
            task.next_fire_at().map(|next| next.to_rfc3339())
        } else {
            None
        };
        if should_remove {
            state.tasks.remove(idx);
        }
        // The fire is saved with the session's state (the debounced writer), so a session restored from it counts the
        // loop from this fire instead of firing at once (box B8). Before, only a later tool call saved it.
        self.resources_persistence.save(&res);

        let background_enabled = res
            .get::<crate::types::resources::SchedulerBackgroundLoops>()
            .is_none_or(|v| v.0);
        let spawn_deps = if foreground || should_remove || !background_enabled {
            None
        } else {
            let events = res.get::<SubagentEventSender>().cloned();
            let session = res.get::<SessionIdResource>().map(|s| s.0.clone());
            events.zip(session)
        };

        drop(res);

        tracing::info!(
            task_id = %task_id,
            schedule = %human_schedule,
            background = spawn_deps.is_some(),
            "Firing scheduled task"
        );
        #[cfg(test)]
        if let Some(hook) = AT_FIRING.with(|hook| hook.borrow_mut().take()) {
            hook();
        }

        let removed_task_id = should_remove.then(|| task_id.clone());

        let run = RunRef {
            kind: if file_fire {
                RunKind::Automation
            } else {
                RunKind::Scheduled
            },
            id: task_id.clone(),
            changed_paths,
        };
        let outcome = match spawn_deps {
            Some((events, parent_session_id)) => {
                self.fire_as_loop_subagent(
                    &events,
                    parent_session_id,
                    &task_id,
                    &prompt,
                    &human_schedule,
                    last_subagent_id,
                    iterations_since_fresh,
                    chain_reset_pending,
                    due_at,
                    &run,
                )
                .await
            }
            None => match self.admit_fire(&task_id, due_at) {
                Admission::Admitted => LoopFireOutcome::Foreground,
                Admission::Duplicate => LoopFireOutcome::Duplicate,
                Admission::Dead => LoopFireOutcome::Dead,
            },
        };

        if matches!(&outcome, LoopFireOutcome::Dead) {
            // Shut down before the fire committed: no spawn, no fire or upsert notification. The cadence advance and
            // a one-shot's removal stand, exactly as 1.0.38 leaves them when shutdown races a fire.
            tracing::info!(task_id = %task_id, "Scheduler shut down before the fire committed; not firing");
            return;
        }

        if matches!(&outcome, LoopFireOutcome::Duplicate) {
            // The cadence is already advanced, as for a fired task; the other scheduler spawned and announced it.
            tracing::info!(task_id = %task_id, "Fire already admitted by another scheduler over this state; skipping");
            return;
        }

        if file_fire {
            // Until this run ends the task's changes are its own: a run that edits its own patterns must not fire
            // itself again. A skipped fire (the coordinator holds a child of the task, or could not say) mutes the
            // task as that background run, so its writes are not admitted, skipped and announced one by one. The fire
            // stays as unticketed as before.
            let mut res = self.resources.lock().await;
            let live: HashSet<String> = res
                .get::<State<SchedulerState>>()
                .into_iter()
                .flat_map(|state| &state.tasks)
                .map(|task| task.id.clone())
                .collect();
            let fires = res.get_or_default::<FileFires>();
            fires.tail.retain(|id, _| live.contains(id));
            fires.known.retain(|id| live.contains(id));
            fires.known.insert(task_id.clone());
            let runs = &mut fires.runs;
            runs.retain(|id, _| live.contains(id));
            runs.insert(
                task_id.clone(),
                FileRun {
                    started: now,
                    background: matches!(
                        outcome,
                        LoopFireOutcome::Spawned(_) | LoopFireOutcome::Skipped
                    ),
                    ended: None,
                    unknown_until: None,
                },
            );
        }

        if matches!(&outcome, LoopFireOutcome::Skipped) {
            let version = self.clock.snapshot();
            let payload = {
                let mut res = self.resources.lock().await;
                let state = res.get_or_default::<State<SchedulerState>>();
                let task = state.tasks.iter_mut().find(|task| task.id == task_id);
                // A skipped file fire does not start the task's minute: the next change fires at once. (A timed task
                // keeps its advance, or a skip would select it again at once.)
                let restored = match task {
                    Some(task) if file_fire && task.last_fired_at == Some(now) => {
                        task.last_fired_at = previous_fire;
                        true
                    }
                    _ => false,
                };
                let payload = res
                    .get::<State<SchedulerState>>()
                    .and_then(|state| state.tasks.iter().find(|task| task.id == task_id))
                    .map(|task| task_created_payload(task, version));
                if restored {
                    self.resources_persistence.save(&res);
                }
                payload
            };
            if let Some(payload) = payload {
                self.notification_handle
                    .send_scheduled_task_created(payload);
            }
            return;
        }

        match outcome {
            LoopFireOutcome::Skipped | LoopFireOutcome::Duplicate | LoopFireOutcome::Dead => {
                unreachable!("skipped, duplicate and dead outcomes returned above")
            }
            LoopFireOutcome::Foreground => {
                let commit = reservation.commit_next(&mut self.clock);
                log_rollover(transition, Some(&task_id), commit.rollover);
                let fire_version = commit.version;
                self.notification_handle
                    .send_scheduled_task_fired(ScheduledTaskFired {
                        task_id,
                        prompt,
                        human_schedule,
                        next_fire_at,
                        subagent_id: None,
                        file_fire,
                        changed_paths: run.changed_paths,
                        generation: fire_version.generation(),
                        revision: fire_version.revision(),
                    });
            }
            LoopFireOutcome::Spawned(id) => {
                let commit = reservation.commit_next(&mut self.clock);
                log_rollover(transition, Some(&task_id), commit.rollover);
                let fire_version = commit.version;
                self.notification_handle
                    .send_scheduled_task_fired(ScheduledTaskFired {
                        task_id,
                        prompt,
                        human_schedule,
                        next_fire_at,
                        subagent_id: Some(id),
                        file_fire,
                        changed_paths: run.changed_paths,
                        generation: fire_version.generation(),
                        revision: fire_version.revision(),
                    });
            }
        }

        if let Some(task_id) = removed_task_id {
            let removal = reservation.commit_next(&mut self.clock);
            debug_assert!(removal.rollover.is_none());
            self.notification_handle
                .send_scheduled_task_removed(task_removed_payload(
                    task_id,
                    ScheduledTaskRemovedReason::Completed,
                    removal.version,
                ));
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn fire_as_loop_subagent(
        &self,
        events: &SubagentEventSender,
        parent_session_id: String,
        task_id: &str,
        prompt: &str,
        human_schedule: &str,
        last_subagent_id: Option<String>,
        iterations_since_fresh: u32,
        chain_reset_pending: bool,
        due_at: DateTime<Utc>,
        run: &RunRef,
    ) -> LoopFireOutcome {
        // Held through the spawn send (see `LOOP_FIRE_GATES`). Looked up through a live scope and never created here:
        // a scheduler that persists nothing, or whose scope has already gone, takes no gate.
        let gate = self.resources_persistence.state_path().and_then(|path| {
            let scopes = STATE_FILE_SCOPES.lock();
            scopes
                .contains_key(path)
                .then(|| LOOP_FIRE_GATES.lock().get(path).cloned())
                .flatten()
        });
        let _gate = match gate {
            Some(gate) => tokio::select! {
                biased;
                _ = self.cancel_token.cancelled() => return LoopFireOutcome::Dead,
                held = gate.lock_owned() => Some(held),
            },
            // A persisted scheduler without a scope is dead (`is_dead`); only one that persists nothing takes no gate.
            None if self.resources_persistence.state_path().is_some() => {
                return LoopFireOutcome::Dead;
            }
            None => None,
        };
        let prev_snapshot = match &last_subagent_id {
            Some(prev_id) => {
                let (respond_to, rx) = tokio::sync::oneshot::channel();
                let query_sent = events
                    .0
                    .send(SubagentEvent::Query(SubagentQueryRequest {
                        subagent_id: prev_id.clone(),
                        parent_session_id: Some(parent_session_id.clone()),
                        block: false,
                        timeout_ms: None,
                        respond_to,
                    }))
                    .is_ok();
                if query_sent {
                    tokio::select! {
                        biased;
                        _ = self.cancel_token.cancelled() => return LoopFireOutcome::Dead,
                        snapshot = rx => match snapshot {
                            Ok(s) => s,
                            Err(_) => return LoopFireOutcome::Skipped,
                        },
                        _ = tokio::time::sleep(Duration::from_secs(10)) => {
                            tracing::warn!(
                                task_id = %task_id,
                                previous_subagent = %prev_id,
                                "Loop in-flight query timed out; skipping this fire"
                            );
                            return LoopFireOutcome::Skipped;
                        }
                    }
                } else {
                    // Coordinator channel closed — cannot verify whether the
                    // previous iteration is still running. Skip rather than
                    // treating this as "no previous snapshot", which could
                    // fall through to Foreground inject and double-execute.
                    tracing::warn!(
                        task_id = %task_id,
                        previous_subagent = %prev_id,
                        "Loop in-flight query send failed (coordinator unavailable); skipping this fire"
                    );
                    return LoopFireOutcome::Skipped;
                }
            }
            None => None,
        };

        if let Some(snapshot) = &prev_snapshot
            && matches!(
                snapshot.status,
                SubagentSnapshotStatus::Initializing | SubagentSnapshotStatus::Running { .. }
            )
        {
            tracing::info!(
                task_id = %task_id,
                previous_subagent = %snapshot.subagent_id,
                "Skipping loop fire: previous iteration still running"
            );
            return LoopFireOutcome::Skipped;
        }

        // The coordinator, not this scheduler's anchor, is the record of whether the task has a live or queued child:
        // ask it before every background admission. A replacement scheduler (zero-turn model switch) loads the state
        // from before the replaced scheduler's fire, so its anchor can be empty while that child still runs.
        let (respond_to, rx) = tokio::sync::oneshot::channel();
        let unit_query_sent = events
            .0
            .send(SubagentEvent::LoopUnitActive(
                SubagentLoopUnitActiveRequest {
                    task_id: task_id.to_string(),
                    respond_to,
                },
            ))
            .is_ok();
        if !unit_query_sent && last_subagent_id.is_some() {
            return LoopFireOutcome::Skipped;
        }
        // With no anchor and no coordinator the spawn send below fails too and takes the 1.0.38 foreground path.
        if unit_query_sent {
            tokio::select! {
                biased;
                _ = self.cancel_token.cancelled() => return LoopFireOutcome::Dead,
                active = rx => match active {
                    Ok(LoopUnitState::Active) => {
                        tracing::info!(
                            task_id = %task_id,
                            "Skipping loop fire: a child of this loop task is still running or queued"
                        );
                        return LoopFireOutcome::Skipped;
                    }
                    Ok(LoopUnitState::Idle { .. }) => {}
                    Err(_) => return LoopFireOutcome::Skipped,
                },
                _ = tokio::time::sleep(Duration::from_secs(10)) => {
                    tracing::warn!(
                        task_id = %task_id,
                        "Loop unit-active query timed out; skipping this fire"
                    );
                    return LoopFireOutcome::Skipped;
                }
            }
        }

        let prev_completed_output = prev_snapshot.as_ref().and_then(|s| match &s.status {
            SubagentSnapshotStatus::Completed { output, .. } => Some(output.clone()),
            _ => None,
        });
        let chain_due_for_restart = iterations_since_fresh >= LOOP_FRESH_CHAIN_EVERY;
        let anchor_usable = prev_completed_output.is_some() && last_subagent_id.is_some();
        let (resume_from, prior_summary, next_iterations_since_fresh) = if chain_reset_pending {
            (None, None, 1)
        } else if chain_due_for_restart || !anchor_usable {
            let summary = prev_completed_output
                .as_deref()
                .map(|o| truncate_chars(o, 600));
            (None, summary, 1)
        } else {
            (last_subagent_id.clone(), None, iterations_since_fresh + 1)
        };

        let subagent_id = uuid::Uuid::now_v7().to_string();
        let (poll, delete, create) = {
            let Some(res) = self.lock_resources_unless_cancelled().await else {
                return LoopFireOutcome::Dead;
            };
            let names = res.get::<NativeToolClientNames>();
            let poll = res
                .get::<TemplateRenderer>()
                .and_then(|renderer| renderer.tool_for_kind(ToolKind::BackgroundTaskAction))
                .map(str::to_owned);
            let delete = names.and_then(|n| n.0.get("scheduler_delete").cloned());
            let create = names.and_then(|n| n.0.get("scheduler_create").cloned());
            (poll, delete, create)
        };
        let framed_prompt = if run.kind == RunKind::Automation {
            prompt.to_owned()
        } else {
            format_loop_iteration_prompt_with_tools(
                prompt,
                task_id,
                human_schedule,
                prior_summary.as_deref(),
                ScheduledWakeupTools {
                    child: child_poll(poll.as_deref(), last_subagent_id.as_deref()),
                    schedule: schedule_tool_names(delete.as_deref(), create.as_deref()),
                },
            )
        };
        let description = format!(
            "loop: {} ({human_schedule})",
            truncate_chars(prompt.lines().next().unwrap_or(prompt), 60)
        );

        {
            let Some(mut res) = self.lock_resources_unless_cancelled().await else {
                return LoopFireOutcome::Dead;
            };
            if !run.changed_paths.is_empty() && !super::files::trusted(&res) {
                return LoopFireOutcome::Skipped;
            }
            let state = res.get_or_default::<State<SchedulerState>>();
            let Some(task) = state.tasks.iter_mut().find(|t| t.id == task_id) else {
                tracing::info!(task_id = %task_id, "Loop task deleted mid-fire; not spawning");
                return LoopFireOutcome::Skipped;
            };
            // The commit, after every skip and before the spawn send: a skipped fire does not consume the admission.
            match self.admit_fire(task_id, due_at) {
                Admission::Admitted => {}
                Admission::Duplicate => return LoopFireOutcome::Duplicate,
                Admission::Dead => return LoopFireOutcome::Dead,
            }
            task.last_subagent_id = Some(subagent_id.clone());
            task.iterations_since_fresh = next_iterations_since_fresh;
            task.chain_reset_pending = false;
        }

        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let request = SubagentRequest {
            id: subagent_id.clone(),
            prompt: framed_prompt,
            description,
            subagent_type: "general-purpose".to_string(),
            parent_session_id,
            parent_prompt_id: None,
            resume_from,
            cwd: None,
            runtime_overrides: SubagentRuntimeOverrides {
                completion_output_cap: Some(LOOP_COMPLETION_OUTPUT_CAP),
                spawn_depth: Some(0),
                loop_task_id: Some(task_id.to_string()),
                run: Some(run.clone()),
                ..Default::default()
            },
            run_in_background: true,
            surface_completion: true,
            await_to_completion: false,
            fork_context: false,
            owner: SubagentOwner::Task,
            // Session shutdown cancels a fire the coordinator still has queued at the concurrent limit; a scheduler
            // replacement does not (see `SchedulerScope`).
            cancel_token: self
                .loop_spawn_cancel
                .as_ref()
                .unwrap_or(&self.cancel_token)
                .child_token(),
            tool_call_id: None,
        };

        if events
            .0
            .send(SubagentEvent::Spawn(SubagentSpawnRequest {
                request: Box::new(request),
                result_tx,
                registered_tx: None,
                // A scheduler fire is harness-internal: its records route to the parent actor (design F5 §5.5).
                parent_writer: None,
            }))
            .is_err()
        {
            // A send that failed because the session is shutting down publishes no Foreground fire into it. The
            // admission stays: it is removed with the scope.
            if self.is_dead() {
                return LoopFireOutcome::Dead;
            }
            let Some(mut res) = self.lock_resources_unless_cancelled().await else {
                return LoopFireOutcome::Dead;
            };
            let state = res.get_or_default::<State<SchedulerState>>();
            if let Some(task) = state.tasks.iter_mut().find(|t| t.id == task_id) {
                // Restore the full pre-fire snapshot, including a pending
                // chain reset the aborted spawn had consumed — losing it
                // would let a later fire resume the old chain under a new
                // prompt.
                task.last_subagent_id = last_subagent_id;
                task.iterations_since_fresh = iterations_since_fresh;
                task.chain_reset_pending = chain_reset_pending;
            }
            return LoopFireOutcome::Foreground;
        }

        let resources = self.resources.clone();
        let guard_task_id = task_id.to_string();
        let spawned_id = subagent_id.clone();
        tokio::spawn(async move {
            let Ok(result) = result_rx.await else {
                return;
            };
            if result.error.is_none() {
                return;
            }
            tracing::warn!(
                task_id = %guard_task_id,
                subagent_id = %spawned_id,
                error = ?result.error,
                "Loop iteration spawn failed; clearing chain anchor"
            );
            let mut res = resources.lock().await;
            let state = res.get_or_default::<State<SchedulerState>>();
            if let Some(task) = state
                .tasks
                .iter_mut()
                .find(|t| t.last_subagent_id.as_deref() == Some(spawned_id.as_str()))
            {
                task.last_subagent_id = None;
                task.iterations_since_fresh = 0;
            }
        });

        LoopFireOutcome::Spawned(subagent_id)
    }

    async fn announce_existing_tasks(&self) {
        let version = self.clock.snapshot();
        let snapshot: Vec<ScheduledTaskCreated> = {
            let res = self.resources.lock().await;
            let Some(state) = res.get::<State<SchedulerState>>() else {
                return;
            };
            if state.tasks.is_empty() {
                return;
            }
            let now = Utc::now();
            // Iteration order matters: the pager sorts the tasks pane by
            // created_at, but every re-announced task gets a synthetic
            // `Instant::now()` on the pager side, so the relative order is
            // determined by the order we send notifications here. Keep
            // state.tasks as a Vec so insertion order survives.
            state
                .tasks
                .iter()
                .filter(|task| task.recurring || task.next_fire_at().is_some_and(|next| next > now))
                .map(|task| task_created_payload(task, version))
                .collect()
        };

        tracing::info!(
            count = snapshot.len(),
            "Re-announcing scheduled tasks after restore"
        );

        for created in snapshot {
            self.notification_handle
                .send_scheduled_task_created(created);
        }
    }

    /// P189: the tasks that came due while paused (what a fold would fold), without changing anything.
    async fn due_while_paused(&self) -> Vec<FoldedFire> {
        let now = Utc::now();
        let mut res = self.resources.lock().await;
        // A timed run that would be skipped in an untrusted folder is not handed to the next turn either.
        if super::files::untrusted_for_timers(&res) {
            return Vec::new();
        }
        let state = res.get_or_default::<State<SchedulerState>>();
        state
            .tasks
            .iter()
            .filter(|task| {
                !self.blocked_expiries.contains(&task.id)
                    && !task.is_expired(now)
                    && task.next_fire_at().is_some_and(|next| next <= now)
            })
            .map(|task| FoldedFire {
                task_id: task.id.clone(),
                prompt: task.prompt.clone(),
                human_schedule: task.human_schedule(),
            })
            .collect()
    }

    /// P189: fold exactly `due` (the tasks a reply listed): a recurring task advances to its next interval, a
    /// one-shot (durable or not; a normal fire removes both the same way) is removed. A task that changed
    /// meanwhile (gone, no longer due) is left alone.
    async fn fold(&mut self, due: &[FoldedFire]) {
        let now = Utc::now();
        let ids: std::collections::HashSet<&str> = due.iter().map(|f| f.task_id.as_str()).collect();
        let mut removed = Vec::new();
        let mut changed = false;
        {
            let mut res = self.resources.lock().await;
            let state = res.get_or_default::<State<SchedulerState>>();
            let blocked = &self.blocked_expiries;
            state.tasks.retain_mut(|task| {
                if !ids.contains(task.id.as_str())
                    || blocked.contains(&task.id)
                    || task.is_expired(now)
                    || task.next_fire_at().is_none_or(|next| next > now)
                {
                    return true;
                }
                changed = true;
                if task.recurring {
                    task.last_fired_at = Some(now);
                    true
                } else {
                    removed.push(task.id.clone());
                    false
                }
            });
        }
        if changed && let Err(error) = self.persist_resources().await {
            tracing::warn!(%error, "Folded scheduler fires were not persisted");
        }
        for task_id in removed {
            let mut reservation = self.clock.prepare_transition(1);
            let commit = reservation.commit_next(&mut self.clock);
            log_rollover("fold", Some(&task_id), commit.rollover);
            self.notification_handle
                .send_scheduled_task_removed(task_removed_payload(
                    task_id,
                    ScheduledTaskRemovedReason::Completed,
                    commit.version,
                ));
        }
    }

    async fn set_pause_owner(&self, owner: Option<u64>) {
        self.resources.lock().await.insert(SchedulerPaused(owner));
    }

    async fn pause_owner(&self) -> Option<u64> {
        self.resources
            .lock()
            .await
            .get::<SchedulerPaused>()
            .and_then(|paused| paused.0)
    }

    async fn set_task_paused(&mut self, id: &str, paused: bool) -> Result<(), SchedulerError> {
        if let Some(pending) = &self.pending_removal {
            return Err(SchedulerError::RemovalPending(pending.task_id.clone()));
        }
        let mut res = self.resources.lock().await;
        let state = res.get_or_default::<State<SchedulerState>>();
        let task = state
            .tasks
            .iter_mut()
            .find(|task| task.id == id)
            .ok_or_else(|| SchedulerError::TaskNotFound(id.to_owned()))?;
        if task.paused == paused {
            return Ok(());
        }
        task.paused = paused;
        // A resume restarts an overdue cadence from now, as a trigger update does, instead of making up the pause
        // with an immediate fire.
        if !paused && task.recurring && task.on_files.is_empty() {
            let now = Utc::now();
            let anchor = task.last_fired_at.unwrap_or(task.created_at);
            if task.fire_after(anchor).is_some_and(|next| next <= now) {
                task.last_fired_at = Some(now);
            }
        }
        let mut reservation = self.clock.prepare_transition(1);
        let commit = reservation.commit_next(&mut self.clock);
        let update = task_created_payload(task, commit.version);
        self.resources_persistence.save(&res);
        drop(res);
        log_rollover("set task pause", Some(id), commit.rollover);
        self.notification_handle.send_scheduled_task_created(update);
        Ok(())
    }

    async fn handle_command(&mut self, cmd: SchedulerCommand) {
        match cmd {
            SchedulerCommand::SetPaused {
                op,
                paused,
                fold_overdue,
                reply,
                fold,
            } => {
                if paused {
                    self.set_pause_owner(Some(op)).await;
                    let _ = reply.send(FoldReply::default());
                    return;
                }
                // A resume applies only to the pause its op set (idempotent, and a withdrawn park's late resume
                // never unpauses the park that replaced it).
                if self.pause_owner().await != Some(op) {
                    let _ = reply.send(FoldReply {
                        id: fold.as_ref().map(|f| f.id),
                        fires: Vec::new(),
                    });
                    return;
                }
                if !fold_overdue {
                    self.set_pause_owner(None).await;
                    let _ = reply.send(FoldReply::default());
                    return;
                }
                let due = self.due_while_paused().await;
                match fold {
                    // Transaction: list, wait (still paused) for a commit with the SAME id, fold only on it. A
                    // reply nobody can receive (the caller gave up) starts no wait and folds nothing.
                    Some(FoldTxn { id, commit }) => {
                        let listed = due.clone();
                        let delivered = reply
                            .send(FoldReply {
                                id: Some(id),
                                fires: due,
                            })
                            .is_ok();
                        if delivered
                            && !listed.is_empty()
                            && matches!(
                                tokio::time::timeout(super::types::FOLD_COMMIT_WAIT, commit).await,
                                Ok(Ok(committed)) if committed == id
                            )
                        {
                            self.fold(&listed).await;
                        }
                    }
                    None => {
                        self.fold(&due).await;
                        let _ = reply.send(FoldReply {
                            id: None,
                            fires: due,
                        });
                    }
                }
                self.set_pause_owner(None).await;
            }
            SchedulerCommand::Create { task, reply } => {
                if let Some(pending) = &self.pending_removal {
                    let _ =
                        reply.send(Err(SchedulerError::RemovalPending(pending.task_id.clone())));
                    return;
                }
                let mut res = self.resources.lock().await;
                let state = res.get_or_default::<State<SchedulerState>>();
                if state.tasks.len() >= MAX_SCHEDULED_TASKS {
                    let _ = reply.send(Err(SchedulerError::TaskLimitReached(MAX_SCHEDULED_TASKS)));
                    return;
                }
                let mut reservation = self.clock.prepare_transition(1);
                state.tasks.push(task.clone());
                let warnings = super::files::warnings(&res, &task.on_files);
                self.resources_persistence.save(&res);
                let commit = reservation.commit_next(&mut self.clock);
                log_rollover("create", Some(&task.id), commit.rollover);
                let mut payload = task_created_payload(&task, commit.version);
                payload.warnings = warnings.clone();
                self.notification_handle
                    .send_scheduled_task_created(payload);
                let _ = reply.send(Ok((task, warnings)));
            }
            SchedulerCommand::Update {
                id,
                prompt,
                trigger,
                reply,
            } => {
                if let Some(pending) = &self.pending_removal {
                    let _ =
                        reply.send(Err(SchedulerError::RemovalPending(pending.task_id.clone())));
                    return;
                }
                let mut res = self.resources.lock().await;
                let state = res.get_or_default::<State<SchedulerState>>();
                let Some(index) = state.tasks.iter().position(|task| task.id == id) else {
                    let _ = reply.send(Err(SchedulerError::TaskNotFound(id)));
                    return;
                };
                let mut reservation = self.clock.prepare_transition(1);
                let task = &mut state.tasks[index];
                let trigger_changed = trigger.is_some();
                let old_files = task.on_files.clone();
                if let Some(prompt) = prompt {
                    // A new prompt is a new job: the next fire starts a fresh
                    // transcript. The anchor is kept (not cleared) so the
                    // in-flight guard still sees a running old iteration —
                    // clearing it here would let the next fire double-spawn.
                    if prompt != task.prompt {
                        task.chain_reset_pending = true;
                        task.iterations_since_fresh = 0;
                    }
                    task.prompt = prompt;
                }
                if let Some(trigger) = trigger {
                    trigger.apply(task);
                    let now = Utc::now();
                    let anchor = task.last_fired_at.unwrap_or(task.created_at);
                    if task.fire_after(anchor).is_some_and(|next| next <= now) {
                        task.last_fired_at = Some(now);
                    }
                }
                let updated = task.clone();
                if updated.on_files != old_files {
                    // Changes held under the old patterns fire the new trigger only if they match it.
                    let fires = res.get_or_default::<FileFires>();
                    for held in [&mut fires.trailing, &mut fires.tail] {
                        let Some(paths) = held.remove(&id) else {
                            continue;
                        };
                        let paths = paths.into_iter().map(PathBuf::from).collect::<Vec<_>>();
                        let kept = super::files::changed_paths(&updated.on_files, &paths);
                        if !kept.is_empty() {
                            held.insert(id.clone(), kept);
                        }
                    }
                }
                let warnings = if trigger_changed {
                    super::files::warnings(&res, &updated.on_files)
                } else {
                    Vec::new()
                };
                self.resources_persistence.save(&res);
                drop(res);

                let commit = reservation.commit_next(&mut self.clock);
                log_rollover("update", Some(&id), commit.rollover);
                let mut payload = task_created_payload(&updated, commit.version);
                payload.warnings = warnings.clone();
                self.notification_handle
                    .send_scheduled_task_created(payload);
                let _ = reply.send(Ok((updated, warnings)));
            }
            SchedulerCommand::SetTaskPaused { id, paused, reply } => {
                let _ = reply.send(self.set_task_paused(&id, paused).await);
            }
            SchedulerCommand::RunNow { id, reply } => {
                let result = if let Some(pending) = &self.pending_removal {
                    Err(SchedulerError::RemovalPending(pending.task_id.clone()))
                } else {
                    let res = self.resources.lock().await;
                    let exists = res.get::<State<SchedulerState>>().is_some_and(|state| {
                        state
                            .tasks
                            .iter()
                            .any(|task| task.id == id && !task.is_expired(Utc::now()))
                    });
                    drop(res);
                    if exists {
                        self.fire_task(Some(&id), Vec::new()).await;
                        Ok(())
                    } else {
                        Err(SchedulerError::TaskNotFound(id))
                    }
                };
                let _ = reply.send(result);
            }
            SchedulerCommand::Event { paths, seen } => {
                if self.pending_removal.is_some() {
                    return;
                }
                let now = Utc::now();
                let (mut matched, ask) = {
                    let mut res = self.resources.lock().await;
                    let coordinator = res.get::<SubagentEventSender>().is_some()
                        && res
                            .get::<crate::types::resources::SchedulerBackgroundLoops>()
                            .is_none_or(|v| v.0);
                    let mut fired_before = HashSet::new();
                    let matched = res
                        .get::<State<SchedulerState>>()
                        .into_iter()
                        .flat_map(|state| &state.tasks)
                        .filter(|task| {
                            !task.paused && !task.on_files.is_empty() && !task.is_expired(now)
                        })
                        .filter_map(|task| {
                            let matched = super::files::changed_paths(&task.on_files, &paths);
                            if !matched.is_empty()
                                && coordinator
                                && !task.foreground
                                && task.last_fired_at.is_some()
                            {
                                fired_before.insert(task.id.clone());
                            }
                            (!matched.is_empty())
                                .then(|| (task.id.clone(), file_window_closes(task), matched))
                        })
                        .collect::<Vec<_>>();
                    let fires = res.get_or_default::<FileFires>();
                    let mut free = Vec::new();
                    let mut ask = Vec::new();
                    for entry in matched {
                        // A child started by the scheduler this one replaced may still run, or have just ended: ask the
                        // coordinator once, as for a run this scheduler recorded itself.
                        if fired_before.contains(&entry.0) && fires.known.insert(entry.0.clone()) {
                            fires.runs.entry(entry.0.clone()).or_insert(FileRun {
                                started: seen,
                                background: true,
                                ended: None,
                                unknown_until: None,
                            });
                        }
                        match own_run(&mut fires.runs, &entry.0, seen) {
                            OwnRun::None => free.push(entry),
                            OwnRun::Running => {}
                            OwnRun::Tail => hold_tail(&mut fires.tail, entry.0, entry.2),
                            OwnRun::Ask => ask.push(entry),
                        }
                    }
                    (free, ask)
                };
                // The grace counts from when the coordinator saw the child end to when the watcher saw the change, never
                // to this question or to when the scheduler got round to it: a change after the grace fires, one inside
                // it is held. A change made while a child still runs is held the same way, and never fires by itself.
                // A coordinator that no longer knows the end means it is long past. Unknown counts as running.
                for entry in ask {
                    let state = self.background_file_run_state(&entry.0).await;
                    let now = Utc::now();
                    let mut res = self.resources.lock().await;
                    let fires = res.get_or_default::<FileFires>();
                    let Some(run) = fires.runs.get_mut(&entry.0) else {
                        continue;
                    };
                    match state {
                        Some(LoopUnitState::Active) => {
                            hold_tail(&mut fires.tail, entry.0, entry.2);
                            continue;
                        }
                        Some(LoopUnitState::Idle {
                            last_ended: Some(ended),
                        }) => run.ended = Some(ended),
                        Some(LoopUnitState::Idle { last_ended: None }) => {
                            fires.runs.remove(&entry.0);
                        }
                        None => {
                            run.unknown_until = Some(now + FILE_RUN_UNKNOWN_HOLD);
                            continue;
                        }
                    }
                    match own_run(&mut fires.runs, &entry.0, seen) {
                        OwnRun::None => matched.push(entry),
                        OwnRun::Tail => hold_tail(&mut fires.tail, entry.0, entry.2),
                        OwnRun::Running | OwnRun::Ask => {}
                    }
                }
                let due = {
                    let mut res = self.resources.lock().await;
                    // At most one fire a minute per task: a change inside the minute is held and fires once, with
                    // every change held since, when the minute closes (`fire_next_task`).
                    let fires = res.get_or_default::<FileFires>();
                    let mut due = Vec::new();
                    for (id, closes, matched) in matched {
                        let held = super::files::merge_changed(
                            fires.tail.remove(&id).unwrap_or_default(),
                            fires.trailing.remove(&id).unwrap_or_default(),
                        );
                        let changed = super::files::merge_changed(held, matched);
                        if closes <= now {
                            due.push((id, changed));
                        } else {
                            fires.trailing.insert(id, changed);
                        }
                    }
                    due
                };
                for (id, changed) in due {
                    self.fire_task(Some(&id), changed).await;
                }
            }
            SchedulerCommand::FileRunEnded { task_id } => {
                let mut res = self.resources.lock().await;
                if let Some(run) = res.get_or_default::<FileFires>().runs.get_mut(&task_id) {
                    run.ended.get_or_insert_with(Utc::now);
                }
            }
            SchedulerCommand::Delete { id, reply } => {
                if self
                    .pending_removal
                    .as_ref()
                    .is_some_and(|pending| pending.task_id == id)
                {
                    let _ = reply.send(self.complete_pending_removal().await);
                    return;
                }
                if let Some(pending) = &self.pending_removal {
                    let _ =
                        reply.send(Err(SchedulerError::RemovalPending(pending.task_id.clone())));
                    return;
                }

                let mut res = self.resources.lock().await;
                let state = res.get_or_default::<State<SchedulerState>>();
                let Some(index) = state.tasks.iter().position(|task| task.id == id) else {
                    let _ = reply.send(Ok(false));
                    return;
                };
                // A replay create may exist even for a currently non-durable task.
                if self.notification_handle.durable_targets() == DurableNotificationTargets::None {
                    let _ = reply.send(Err(SchedulerError::NoDurableNotificationConsumer));
                    return;
                }
                state.tasks.remove(index);
                drop(res);
                self.pending_removal = Some(PendingDurableRemoval {
                    task_id: id,
                    reservation: self.clock.prepare_transition(1),
                });
                let _ = reply.send(self.complete_pending_removal().await);
            }
            SchedulerCommand::List { reply } => {
                let res = self.resources.lock().await;
                let tasks = res
                    .get::<State<SchedulerState>>()
                    .map(|state| state.tasks.clone())
                    .unwrap_or_default();
                let _ = reply.send(SchedulerSnapshot {
                    version: self.clock.snapshot(),
                    tasks,
                });
            }
        }
    }
}

// Tests: runs once where a fire logs "Firing scheduled task" (resources released, nothing committed yet). Not a tracing
// subscriber hook: a callsite first hit on another test thread while one scoped dispatcher is live takes that thread's
// (empty) interest (tracing-core `has_just_one`), so such a hook could miss the event.
#[cfg(test)]
thread_local! {
    static AT_FIRING: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    /// Hang guard for anything a test REQUIRES to arrive (a notification, an expiry, a reply).
    /// Most of these follow a durable write (`sync_all` on the file and its directory), which the
    /// product itself allows `DURABILITY_BARRIER_TIMEOUT` (30 s); a 1-2 s guard failed whenever a
    /// loaded disk took longer to fsync. Waits that assert something does NOT arrive keep their
    /// short windows.
    const MUST_ARRIVE: Duration = Duration::from_secs(60);
    const _: () = assert!(MUST_ARRIVE.as_secs() > super::DURABILITY_BARRIER_TIMEOUT.as_secs());
    use super::*;
    use crate::implementations::fuigo_build::scheduler::types::{
        FoldId, FoldTxn, ScheduledTask, SchedulerHandle, scheduler_tool_error,
    };
    use crate::notification::{AcknowledgedToolNotification, ToolNotification};
    use crate::types::resources::{Resources, WebCitationCounter};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    macro_rules! notification {
        ($event:expr, $variant:ident) => {{
            let ToolNotification::$variant(event) = $event else {
                panic!(concat!("expected ", stringify!($variant)));
            };
            event
        }};
    }

    fn make_durable_actor(
        tasks: Vec<ScheduledTask>,
        persistence: Arc<crate::persistence::ResourcesPersistence>,
    ) -> (
        SchedulerHandle,
        CancellationToken,
        mpsc::UnboundedReceiver<AcknowledgedToolNotification>,
        SharedResources,
    ) {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.register_state::<WebCitationCounter>();
        resources.get_or_default::<State<SchedulerState>>().tasks = tasks;
        let shared = Arc::new(Mutex::new(resources));
        let (notification_handle, notifications) = ToolNotificationHandle::acknowledged_channel();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();
        tokio::spawn(
            SchedulerActor {
                resources: shared.clone(),
                resources_persistence: persistence,
                notification_handle,
                cmd_rx,
                cancel_token: cancel_token.clone(),
                clock: SchedulerClock::new(),
                pending_removal: None,
                blocked_expiries: HashSet::new(),
                loop_spawn_cancel: None,
            }
            .run(),
        );
        (SchedulerHandle(cmd_tx), cancel_token, notifications, shared)
    }

    async fn delete(handle: &SchedulerHandle, id: &str) -> Result<bool, SchedulerError> {
        let (reply, response) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Delete {
                id: id.into(),
                reply,
            })
            .unwrap();
        response.await.unwrap()
    }

    async fn next_acknowledged(
        notifications: &mut mpsc::UnboundedReceiver<AcknowledgedToolNotification>,
    ) -> AcknowledgedToolNotification {
        tokio::time::timeout(MUST_ARRIVE, notifications.recv())
            .await
            .expect("notification timeout")
            .expect("notification channel closed")
    }

    fn expired_task(id: &str, durable: bool) -> ScheduledTask {
        let mut task = ScheduledTask::new(1, id.into(), true, durable);
        task.id = id.into();
        task.created_at = Utc::now() - chrono::Duration::seconds(10);
        task.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        task.foreground = true;
        task
    }

    fn due_one_shot(id: &str) -> ScheduledTask {
        let mut task = ScheduledTask::new(1, id.into(), false, false);
        task.id = id.into();
        task.created_at = Utc::now() - chrono::Duration::seconds(10);
        task
    }

    fn auto_acknowledged_notifications() -> (
        ToolNotificationHandle,
        mpsc::UnboundedReceiver<ToolNotification>,
    ) {
        let (plain, notifications) = ToolNotificationHandle::channel();
        let (acknowledged, mut deliveries) = ToolNotificationHandle::acknowledged_channel();
        tokio::spawn(async move {
            while let Some(delivery) = deliveries.recv().await {
                if let Some(acknowledgement) = delivery.acknowledgement {
                    let _ = acknowledgement.send(Ok(()));
                }
            }
        });
        (
            ToolNotificationHandle::tee(vec![plain, acknowledged]),
            notifications,
        )
    }

    fn make_boundary_actor(
        tasks: Vec<ScheduledTask>,
        revision: u64,
    ) -> (SchedulerActor, mpsc::UnboundedReceiver<ToolNotification>) {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.get_or_default::<State<SchedulerState>>().tasks = tasks;
        let (notification_handle, notifications) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        (
            SchedulerActor {
                resources: Arc::new(Mutex::new(resources)),
                resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
                notification_handle,
                cmd_rx,
                cancel_token: CancellationToken::new(),
                clock: SchedulerClock::at_revision_for_test(revision),
                pending_removal: None,
                blocked_expiries: HashSet::new(),
                loop_spawn_cancel: None,
            },
            notifications,
        )
    }

    #[tokio::test]
    async fn pause_resume_and_run_now_use_the_same_task() {
        let mut task = ScheduledTask::new(3600, "check".into(), true, false);
        task.foreground = true;
        task.created_at = Utc::now() - chrono::Duration::hours(2);
        let id = task.id.clone();
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], 0);
        for paused in [true, false] {
            let (reply, result) = tokio::sync::oneshot::channel();
            actor
                .handle_command(SchedulerCommand::SetTaskPaused {
                    id: id.clone(),
                    paused,
                    reply,
                })
                .await;
            result.await.unwrap().unwrap();
            let update = notification!(notifications.try_recv().unwrap(), ScheduledTaskCreated);
            assert_eq!(update.paused, paused);
            assert_eq!(update.next_fire_at.is_none(), paused);
            if paused {
                actor.fire_next_task().await;
                assert!(notifications.try_recv().is_err());
            }
        }
        let (reply, result) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::RunNow {
                id: id.clone(),
                reply,
            })
            .await;
        result.await.unwrap().unwrap();
        let fire = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert_eq!(fire.task_id, id);
        actor.fire_next_task().await;
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn overdue_cron_catches_up_once_after_restore() {
        let mut task = ScheduledTask::new(50_000, "check".into(), true, true);
        task.foreground = true;
        task.cron = Some("0 0 * * *".into());
        task.created_at = Utc::now() - chrono::Duration::days(3);
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], 0);
        actor.announce_existing_tasks().await;
        let created = notification!(notifications.try_recv().unwrap(), ScheduledTaskCreated);
        assert_eq!(created.human_schedule, "cron 0 0 * * *");
        actor.fire_next_task().await;
        let fire = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert!(!fire.file_fire);
        assert!(fire.changed_paths.is_empty());
        actor.fire_next_task().await;
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn file_events_require_trust_and_debounce_before_queueing_foreground() {
        use super::super::types::SchedulerFolderTrust;
        use crate::types::resources::Cwd;
        let mut task = ScheduledTask::new(0, "check".into(), true, false);
        task.foreground = true;
        task.on_files = vec!["src/**".into()];
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], 0);
        let event = || SchedulerCommand::Event {
            paths: vec!["src/code.rs".into(), "other".into(), "src/bad\nname".into()],
            seen: Utc::now(),
        };
        actor.handle_command(event()).await;
        assert!(notifications.try_recv().is_err());
        {
            let mut resources = actor.resources.lock().await;
            resources.insert(Cwd("/repo".into()));
            resources.insert(SchedulerFolderTrust(|_| true));
        }
        actor.handle_command(event()).await;
        let fired = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert!(fired.file_fire);
        assert_eq!(fired.prompt, "check");
        assert_eq!(fired.changed_paths, ["src/code.rs"]);
        assert_eq!(fired.next_fire_at, None);
        actor.handle_command(event()).await;
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn resuming_an_overdue_task_waits_a_full_interval() {
        let mut task = ScheduledTask::new(3600, "check".into(), true, false);
        task.foreground = true;
        task.created_at = Utc::now() - chrono::Duration::hours(2);
        let id = task.id.clone();
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], 0);
        let mut resumed = None;
        for paused in [true, false] {
            let (reply, result) = tokio::sync::oneshot::channel();
            actor
                .handle_command(SchedulerCommand::SetTaskPaused {
                    id: id.clone(),
                    paused,
                    reply,
                })
                .await;
            result.await.unwrap().unwrap();
            resumed = Some(notification!(
                notifications.try_recv().unwrap(),
                ScheduledTaskCreated
            ));
        }
        let next: DateTime<Utc> = resumed.unwrap().next_fire_at.unwrap().parse().unwrap();
        assert!(next > Utc::now() + chrono::Duration::minutes(59), "{next}");
        actor.fire_next_task().await;
        assert!(
            notifications.try_recv().is_err(),
            "a resume must not fire the overdue task at once"
        );
    }

    /// A timed task does not run in a folder that is not trusted: the fire is skipped with one notice, the task stays,
    /// an explicit run still runs, and it runs again once the folder is trusted.
    #[tokio::test]
    async fn timed_fires_are_skipped_in_an_untrusted_folder_and_say_so_once() {
        use super::super::types::SchedulerFolderTrust;
        use crate::types::resources::Cwd;
        let mut task = ScheduledTask::new(3600, "check".into(), true, false);
        task.foreground = true;
        task.created_at = Utc::now() - chrono::Duration::hours(2);
        let id = task.id.clone();
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], 0);
        {
            let mut resources = actor.resources.lock().await;
            resources.insert(Cwd("/repo".into()));
            resources.insert(SchedulerFolderTrust(|_| false));
        }
        actor.fire_next_task().await;
        let skipped = notification!(notifications.try_recv().unwrap(), ScheduledTaskCreated);
        assert_eq!(skipped.task_id, id);
        assert_eq!(skipped.warnings.len(), 1, "{:?}", skipped.warnings);
        assert!(skipped.warnings[0].contains("not trusted"));
        assert!(
            notifications.try_recv().is_err(),
            "the skipped fire did not run"
        );
        backdate_last_fire(&actor.resources, &id, chrono::Duration::hours(2)).await;
        actor.fire_next_task().await;
        assert!(
            notifications.try_recv().is_err(),
            "a second skip neither runs nor repeats the notice"
        );
        assert!(
            last_fire(&actor.resources, &id).await.is_some(),
            "the task stays"
        );
        let (reply, result) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::RunNow {
                id: id.clone(),
                reply,
            })
            .await;
        result.await.unwrap().unwrap();
        notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        actor
            .resources
            .lock()
            .await
            .insert(SchedulerFolderTrust(|_| true));
        backdate_last_fire(&actor.resources, &id, chrono::Duration::hours(2)).await;
        actor.fire_next_task().await;
        let fire = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert_eq!(fire.task_id, id);
    }

    /// A one-off skipped in an untrusted folder stays pending, is not skipped again and again, and runs once when the
    /// folder is trusted.
    #[tokio::test]
    async fn a_one_off_skipped_in_an_untrusted_folder_stays_pending_and_runs_once_trusted() {
        use super::super::types::SchedulerFolderTrust;
        use crate::types::resources::Cwd;
        let mut task = ScheduledTask::new(1200, "check".into(), false, false);
        task.foreground = true;
        task.created_at = Utc::now() - chrono::Duration::hours(1);
        let id = task.id.clone();
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], 0);
        {
            let mut resources = actor.resources.lock().await;
            resources.insert(Cwd("/repo".into()));
            resources.insert(SchedulerFolderTrust(|_| false));
        }
        actor.fire_next_task().await;
        let skipped = notification!(notifications.try_recv().unwrap(), ScheduledTaskCreated);
        assert_eq!(skipped.task_id, id);
        assert!(skipped.warnings[0].contains("not trusted"));
        let pending = {
            let resources = actor.resources.lock().await;
            let state = resources.get::<State<SchedulerState>>().unwrap();
            let task = state.tasks.iter().find(|t| t.id == id).unwrap();
            (
                task.last_fired_at,
                task.pending_fire_at(Utc::now()).is_some(),
            )
        };
        assert_eq!(pending, (None, true), "not marked as run; still pending");
        assert!(
            actor.compute_next_fire_delay().await >= Duration::from_secs(30),
            "a held one-off is not reselected at once"
        );
        actor.fire_next_task().await;
        assert!(notifications.try_recv().is_err(), "no second skip");
        actor
            .resources
            .lock()
            .await
            .insert(SchedulerFolderTrust(|_| true));
        actor.fire_next_task().await;
        let fire = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert_eq!(fire.task_id, id);
        let resources = actor.resources.lock().await;
        let state = resources.get::<State<SchedulerState>>().unwrap();
        assert!(state.tasks.iter().all(|t| t.id != id), "it ran once");
    }

    /// A resume that folds the tasks that came due while parked hands none of them to the next turn in an untrusted
    /// folder: they stay, and are skipped like any timed run there.
    #[tokio::test]
    async fn a_folding_resume_in_an_untrusted_folder_hands_no_timed_task_to_the_next_turn() {
        use super::super::types::SchedulerFolderTrust;
        use crate::types::resources::Cwd;
        let mut task = ScheduledTask::new(3600, "check".into(), true, false);
        task.foreground = true;
        task.created_at = Utc::now() - chrono::Duration::hours(2);
        let id = task.id.clone();
        let (mut actor, _notifications) = make_boundary_actor(vec![task], 0);
        {
            let mut resources = actor.resources.lock().await;
            resources.insert(Cwd("/repo".into()));
            resources.insert(SchedulerFolderTrust(|_| false));
        }
        for paused in [true, false] {
            let (reply, result) = tokio::sync::oneshot::channel();
            actor
                .handle_command(SchedulerCommand::SetPaused {
                    op: 7,
                    paused,
                    fold_overdue: !paused,
                    reply,
                    fold: None,
                })
                .await;
            assert!(result.await.unwrap().fires.is_empty());
        }
        assert_eq!(
            last_fire(&actor.resources, &id).await,
            None,
            "nothing was folded"
        );
    }

    async fn trusted_file_task(resources: &SharedResources, foreground: bool) -> ScheduledTask {
        use super::super::types::SchedulerFolderTrust;
        use crate::types::resources::Cwd;
        let mut resources = resources.lock().await;
        resources.insert(Cwd("/repo".into()));
        resources.insert(SchedulerFolderTrust(|_| true));
        let mut task = ScheduledTask::new(0, "check".into(), true, false);
        task.foreground = foreground;
        task.on_files = vec!["src/**".into()];
        task
    }

    async fn backdate_last_fire(resources: &SharedResources, id: &str, by: chrono::Duration) {
        let mut resources = resources.lock().await;
        let state = resources.get_or_default::<State<SchedulerState>>();
        let task = state.tasks.iter_mut().find(|t| t.id == id).unwrap();
        task.last_fired_at = task.last_fired_at.map(|last| last - by);
    }

    async fn last_fire(resources: &SharedResources, id: &str) -> Option<DateTime<Utc>> {
        let resources = resources.lock().await;
        resources
            .get::<State<SchedulerState>>()
            .and_then(|state| state.tasks.iter().find(|t| t.id == id))
            .and_then(|task| task.last_fired_at)
    }

    fn file_event(path: &str) -> SchedulerCommand {
        file_event_seen(path, Utc::now())
    }

    /// A change the watcher saw at `seen`, which the scheduler may handle later.
    fn file_event_seen(path: &str, seen: DateTime<Utc>) -> SchedulerCommand {
        SchedulerCommand::Event {
            paths: vec![path.into()],
            seen,
        }
    }

    /// Answers the coordinator as for a finished child until a spawn arrives; `None` when none comes within `wait`.
    async fn spawn_within(
        rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
        wait: Duration,
    ) -> Option<Box<SubagentRequest>> {
        tokio::time::timeout(wait, async {
            loop {
                match rx.recv().await? {
                    SubagentEvent::LoopUnitActive(req) => {
                        let _ = req
                            .respond_to
                            .send(LoopUnitState::Idle { last_ended: None });
                    }
                    SubagentEvent::Query(query) => {
                        let id = query.subagent_id.clone();
                        let completed = SubagentSnapshotStatus::Completed {
                            output: "done".into(),
                            tool_calls: 1,
                            turns: 1,
                            worktree_path: None,
                        };
                        let _ = query
                            .respond_to
                            .send(Some(subagent_snapshot(&id, completed)));
                    }
                    SubagentEvent::Spawn(spawn) => return Some(spawn.request),
                    _ => panic!("unexpected subagent event"),
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    #[tokio::test]
    async fn a_change_inside_the_minute_fires_once_when_the_minute_closes() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        let first = next_subagent_spawn(&mut subagents).await;
        assert_eq!(
            first.runtime_overrides.run.unwrap().changed_paths,
            ["src/a.rs"]
        );
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        // The run ended, past its end grace; the user changes two files inside the minute.
        resources
            .lock()
            .await
            .get_or_default::<FileFires>()
            .runs
            .get_mut(&id)
            .expect("a file run")
            .ended = Some(chrono::Utc::now() - FILE_RUN_END_GRACE);
        handle.0.send(file_event("src/b.rs")).unwrap();
        handle.0.send(file_event("src/c.rs")).unwrap();
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none(),
            "nothing fires inside the minute"
        );
        backdate_last_fire(&resources, &id, chrono::Duration::seconds(61)).await;
        // Any command wakes the actor so it sees the closed window.
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        let trailing = spawn_within(&mut subagents, MUST_ARRIVE)
            .await
            .expect("the changes inside the minute fire when it closes");
        assert_eq!(
            trailing.runtime_overrides.run.unwrap().changed_paths,
            ["src/b.rs", "src/c.rs"]
        );
        // The trailing fire starts a new minute: a later change waits for it again.
        handle.0.send(file_event("src/d.rs")).unwrap();
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none()
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn changing_the_file_patterns_drops_held_changes_the_new_patterns_do_not_match() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        create_file_task(&handle, &mut notifications, task).await;
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        resources
            .lock()
            .await
            .get_or_default::<FileFires>()
            .runs
            .get_mut(&id)
            .expect("a file run")
            .ended = Some(chrono::Utc::now() - FILE_RUN_END_GRACE);
        // Held inside the minute under `src/**`.
        handle.0.send(file_event("src/b.rs")).unwrap();
        scheduler_settled(&handle).await;
        let (reply, updated) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: id.clone(),
                prompt: Some("check the docs".into()),
                trigger: Some(super::super::types::ScheduleTrigger::Files(vec![
                    "docs/**".into(),
                ])),
                reply,
            })
            .unwrap();
        updated.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        backdate_last_fire(&resources, &id, chrono::Duration::seconds(61)).await;
        scheduler_settled(&handle).await;
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none(),
            "a change under the old patterns must not fire the new prompt"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_skipped_file_fire_does_not_start_the_minute() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        // A child of this task is still running: the fire is skipped.
        answer_loop_unit_active(&mut subagents, true).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        assert_eq!(last_fire(&resources, &id).await, None);
        // While that child runs its writes are its own: no new admission, no skip, no notification per write.
        handle.0.send(file_event("src/b.rs")).unwrap();
        answer_loop_unit_active(&mut subagents, true).await;
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(
            notifications.try_recv().is_err(),
            "a skipped file fire mutes its task while the child runs"
        );
        assert!(subagents.try_recv().is_err());
        // The child ended past its grace: the first change after it fires at once, as the skip did not start the
        // minute.
        handle.0.send(file_event("src/c.rs")).unwrap();
        // One second past the grace: the change is stamped when it is sent, before this answer reads its clock.
        answer_loop_unit_ended(
            &mut subagents,
            FILE_RUN_END_GRACE + chrono::Duration::seconds(1),
        )
        .await;
        let spawned = next_subagent_spawn(&mut subagents).await;
        assert_eq!(
            spawned.runtime_overrides.run.unwrap().changed_paths,
            ["src/b.rs", "src/c.rs"],
            "the change made while the child ran rides along (R-433, point 2)"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_save_long_after_the_background_run_ended_fires() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(10)).await;
        // The child ended eight minutes ago; the user saves once.
        handle.0.send(file_event("src/b.rs")).unwrap();
        answer_loop_unit_ended(&mut subagents, chrono::Duration::minutes(8)).await;
        let spawned = spawn_within(&mut subagents, MUST_ARRIVE)
            .await
            .expect("a save long after the run ended fires its task");
        assert_eq!(
            spawned.runtime_overrides.run.unwrap().changed_paths,
            ["src/b.rs"]
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_coordinator_that_forgot_the_run_does_not_mute_its_task() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(10)).await;
        handle.0.send(file_event("src/b.rs")).unwrap();
        answer_loop_unit_active(&mut subagents, false).await;
        let spawned = spawn_within(&mut subagents, MUST_ARRIVE)
            .await
            .expect("a run the coordinator no longer knows does not mute its task");
        assert_eq!(
            spawned.runtime_overrides.run.unwrap().changed_paths,
            ["src/b.rs"]
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn a_run_that_writes_its_watched_file_at_its_very_end_starts_nothing() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        // The child's last write reaches the watcher after the child ended.
        handle.0.send(file_event("src/a.rs")).unwrap();
        answer_loop_unit_ended(&mut subagents, chrono::Duration::seconds(1)).await;
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none(),
            "the run's own last write must not start it again"
        );
        assert!(notifications.try_recv().is_err(), "nothing fires");
        // Inside the grace nothing is asked again and nothing starts; the write is held for the next fire.
        handle.0.send(file_event("src/a.rs")).unwrap();
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(subagents.try_recv().is_err(), "nothing starts");
        backdate_file_run(
            &resources,
            &id,
            chrono::Duration::zero(),
            Some(FILE_RUN_END_GRACE),
        )
        .await;
        handle.0.send(file_event("src/b.rs")).unwrap();
        let spawned = spawn_within(&mut subagents, MUST_ARRIVE)
            .await
            .expect("a later change fires");
        assert_eq!(
            spawned.runtime_overrides.run.unwrap().changed_paths,
            ["src/a.rs", "src/b.rs"],
            "a change inside the grace rides along with the next fire"
        );
        cancel.cancel();
    }

    /// A scheduler that replaced the one whose child ran (the toolset was rebuilt meanwhile) has no record of that run:
    /// the child's last write, seen just after it ended, must not start the task again.
    #[tokio::test]
    async fn a_replacement_scheduler_ignores_the_last_write_of_a_child_it_did_not_start() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        create_file_task(&handle, &mut notifications, task).await;
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        // What a replacement scheduler starts from: the persisted task, none of the replaced one's file-run records.
        *resources.lock().await.get_or_default::<FileFires>() = FileFires::default();
        handle.0.send(file_event("src/a.rs")).unwrap();
        // The coordinator says the child ended a second ago, for any question it is asked.
        let spawned = tokio::time::timeout(Duration::from_millis(1500), async {
            loop {
                match subagents.recv().await? {
                    SubagentEvent::LoopUnitActive(req) => {
                        let _ = req.respond_to.send(LoopUnitState::Idle {
                            last_ended: Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
                        });
                    }
                    SubagentEvent::Query(query) => {
                        let id = query.subagent_id.clone();
                        let completed = SubagentSnapshotStatus::Completed {
                            output: "done".into(),
                            tool_calls: 1,
                            turns: 1,
                            worktree_path: None,
                        };
                        let _ = query
                            .respond_to
                            .send(Some(subagent_snapshot(&id, completed)));
                    }
                    SubagentEvent::Spawn(spawn) => return Some(spawn.request),
                    _ => panic!("unexpected subagent event"),
                }
            }
        })
        .await
        .ok()
        .flatten();
        assert!(
            spawned.is_none(),
            "the child's own last write must not start its task again"
        );
        cancel.cancel();
    }

    /// Creates `task` through the handle and waits for its notification.
    async fn create_file_task(
        handle: &SchedulerHandle,
        notifications: &mut mpsc::UnboundedReceiver<ToolNotification>,
        task: ScheduledTask,
    ) {
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(notifications).await, ScheduledTaskCreated);
    }

    /// Waits until the scheduler has handled everything sent before.
    async fn scheduler_settled(handle: &SchedulerHandle) {
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
    }

    /// R-433 (1): the grace counts from when the watcher saw the change. A scheduler that handles the change after the
    /// grace has passed (busy with other asks) must still hold the child's own last write.
    #[tokio::test]
    async fn a_write_the_watcher_saw_inside_the_grace_is_held_though_handled_after_it() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        create_file_task(&handle, &mut notifications, task).await;
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        // The child ended six seconds ago; the watcher saw its last write half a second after that end.
        let ended = Utc::now() - FILE_RUN_END_GRACE - chrono::Duration::seconds(1);
        let watcher_saw = ended + chrono::Duration::milliseconds(500);
        handle
            .0
            .send(file_event_seen("src/a.rs", watcher_saw))
            .unwrap();
        answer_loop_unit(
            &mut subagents,
            LoopUnitState::Idle {
                last_ended: Some(ended),
            },
        )
        .await;
        scheduler_settled(&handle).await;
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none(),
            "the child's own last write must not start a paid run, however late the scheduler handles it"
        );
        // A save the watcher saw past the grace fires, and the held write rides along.
        handle
            .0
            .send(file_event_seen(
                "src/b.rs",
                ended + FILE_RUN_END_GRACE + chrono::Duration::seconds(1),
            ))
            .unwrap();
        let spawned = spawn_within(&mut subagents, MUST_ARRIVE)
            .await
            .expect("a save past the grace fires");
        assert_eq!(
            spawned.runtime_overrides.run.unwrap().changed_paths,
            ["src/a.rs", "src/b.rs"]
        );
        cancel.cancel();
    }

    /// R-433 (2): a change made while the child still runs is held, never fired by itself, and listed by the next fire.
    #[tokio::test]
    async fn a_change_made_while_the_child_runs_is_held_for_the_next_fire() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        create_file_task(&handle, &mut notifications, task).await;
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        handle.0.send(file_event("src/b.rs")).unwrap();
        answer_loop_unit_active(&mut subagents, true).await;
        scheduler_settled(&handle).await;
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none(),
            "a change while the child runs never fires by itself"
        );
        assert_eq!(
            resources
                .lock()
                .await
                .get_or_default::<FileFires>()
                .tail
                .get(&id)
                .map(Vec::as_slice),
            Some(["src/b.rs".to_owned()].as_slice()),
            "the change is held, not lost"
        );
        handle.0.send(file_event("src/c.rs")).unwrap();
        answer_loop_unit_ended(&mut subagents, chrono::Duration::minutes(8)).await;
        let spawned = spawn_within(&mut subagents, MUST_ARRIVE)
            .await
            .expect("a save after the child ended fires");
        assert_eq!(
            spawned.runtime_overrides.run.unwrap().changed_paths,
            ["src/b.rs", "src/c.rs"]
        );
        cancel.cancel();
    }

    /// R-433 (4): the real coordinator and the real scheduler together. The coordinator records when the task's child
    /// ended and answers with it; the scheduler judges a save by that end. Nothing here answers for the coordinator.
    #[tokio::test]
    async fn the_real_coordinator_and_scheduler_judge_a_save_by_the_childs_real_end() {
        use crate::implementations::fuigo_build::task::coordinator::tests::harness;
        let mut coordinator = harness(false, Duration::from_secs(60));
        let (handle, cancel, mut notifications, resources) =
            make_test_actor_over(0, coordinator.backend.event_sender());
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        create_file_task(&handle, &mut notifications, task).await;
        // The first change fires a background child through the coordinator.
        handle.0.send(file_event("src/a.rs")).unwrap();
        let first = tokio::time::timeout(MUST_ARRIVE, coordinator.requests.recv())
            .await
            .expect("the first change fires a child")
            .unwrap();
        assert_eq!(
            first.runtime_overrides.loop_task_id.as_deref(),
            Some(id.as_str())
        );
        let _ = coordinator.finish.send(());
        // The coordinator records the child's end when the child finishes.
        let ended = tokio::time::timeout(MUST_ARRIVE, async {
            loop {
                match loop_unit_active_of(&coordinator.backend, &id).await {
                    LoopUnitState::Idle {
                        last_ended: Some(ended),
                    } => break ended,
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("the coordinator remembers when the task's child ended");
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        // A write the watcher saw a second after the real end is the run's own: held, nothing starts.
        handle
            .0
            .send(file_event_seen(
                "src/a.rs",
                ended + chrono::Duration::seconds(1),
            ))
            .unwrap();
        scheduler_settled(&handle).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(500), coordinator.requests.recv())
                .await
                .is_err(),
            "the child's own last write must not start another run"
        );
        // A save the watcher saw eight minutes after the real end fires, carrying the held write.
        handle
            .0
            .send(file_event_seen(
                "src/b.rs",
                ended + chrono::Duration::minutes(8),
            ))
            .unwrap();
        let second = tokio::time::timeout(MUST_ARRIVE, coordinator.requests.recv())
            .await
            .expect("a save long after the real end fires")
            .unwrap();
        assert_eq!(
            second.runtime_overrides.run.unwrap().changed_paths,
            ["src/a.rs", "src/b.rs"]
        );
        cancel.cancel();
        coordinator.actor.abort();
    }

    async fn loop_unit_active_of(
        backend: &crate::implementations::fuigo_build::task::backend::ChannelBackend,
        task_id: &str,
    ) -> LoopUnitState {
        let (respond_to, rx) = tokio::sync::oneshot::channel();
        backend
            .sender()
            .send(SubagentEvent::LoopUnitActive(
                crate::implementations::fuigo_build::task::types::SubagentLoopUnitActiveRequest {
                    task_id: task_id.to_owned(),
                    respond_to,
                },
            ))
            .unwrap();
        rx.await.unwrap()
    }

    #[tokio::test]
    async fn a_foreground_file_task_ignores_its_own_writes_while_its_fire_runs() {
        let (mut actor, mut notifications) = make_boundary_actor(Vec::new(), 0);
        let task = trusted_file_task(&actor.resources, true).await;
        let id = task.id.clone();
        actor
            .resources
            .lock()
            .await
            .get_or_default::<State<SchedulerState>>()
            .tasks
            .push(task);
        actor.handle_command(file_event("src/a.rs")).await;
        let fired = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert!(fired.file_fire);
        // The run edits its own pattern more than a minute after the fire.
        backdate_last_fire(&actor.resources, &id, chrono::Duration::minutes(2)).await;
        actor.handle_command(file_event("src/a.rs")).await;
        actor.fire_next_task().await;
        assert!(
            notifications.try_recv().is_err(),
            "the task's own write must not fire it again"
        );
    }

    async fn backdate_file_run(
        resources: &SharedResources,
        id: &str,
        started: chrono::Duration,
        ended: Option<chrono::Duration>,
    ) {
        let mut resources = resources.lock().await;
        let run = resources
            .get_or_default::<FileFires>()
            .runs
            .get_mut(id)
            .expect("a file run");
        run.started -= started;
        if let Some(ended) = ended {
            run.ended = run.ended.map(|at| at - ended);
        }
    }

    #[tokio::test]
    async fn a_foreground_file_task_sees_changes_again_once_its_run_ends() {
        let (mut actor, mut notifications) = make_boundary_actor(Vec::new(), 0);
        let task = trusted_file_task(&actor.resources, true).await;
        let id = task.id.clone();
        actor
            .resources
            .lock()
            .await
            .get_or_default::<State<SchedulerState>>()
            .tasks
            .push(task);
        actor.handle_command(file_event("src/a.rs")).await;
        let _ = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        backdate_last_fire(&actor.resources, &id, chrono::Duration::minutes(2)).await;
        actor
            .handle_command(SchedulerCommand::FileRunEnded {
                task_id: id.clone(),
            })
            .await;
        // A write the watcher reports just after the turn ended is still the run's own.
        actor.handle_command(file_event("src/a.rs")).await;
        assert!(notifications.try_recv().is_err());
        backdate_file_run(
            &actor.resources,
            &id,
            chrono::Duration::zero(),
            Some(FILE_RUN_END_GRACE),
        )
        .await;
        actor.handle_command(file_event("src/b.rs")).await;
        let fired = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert_eq!(fired.changed_paths, ["src/a.rs", "src/b.rs"]);
    }

    #[tokio::test]
    async fn a_lost_run_end_mutes_a_file_task_at_most_its_bound() {
        let (mut actor, mut notifications) = make_boundary_actor(Vec::new(), 0);
        let task = trusted_file_task(&actor.resources, true).await;
        let id = task.id.clone();
        actor
            .resources
            .lock()
            .await
            .get_or_default::<State<SchedulerState>>()
            .tasks
            .push(task);
        actor.handle_command(file_event("src/a.rs")).await;
        let _ = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        backdate_last_fire(&actor.resources, &id, FILE_RUN_MUTE_BOUND).await;
        backdate_file_run(
            &actor.resources,
            &id,
            FILE_RUN_MUTE_BOUND - chrono::Duration::seconds(10),
            None,
        )
        .await;
        actor.handle_command(file_event("src/a.rs")).await;
        assert!(notifications.try_recv().is_err(), "still inside the bound");
        backdate_file_run(&actor.resources, &id, chrono::Duration::seconds(10), None).await;
        actor.handle_command(file_event("src/a.rs")).await;
        let fired = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        assert!(fired.file_fire);
    }

    #[tokio::test]
    async fn a_background_file_task_ignores_its_own_writes_while_its_child_runs() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        // The child writes its own pattern more than a minute after the fire, while it still runs.
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        handle.0.send(file_event("src/a.rs")).unwrap();
        answer_loop_unit_active(&mut subagents, true).await;
        // Nothing fires; the write is held for the next fire.
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none(),
            "the child's own write must not fire its task"
        );
        // The coordinator reports the child ended just now: a write the watcher reports just after is still the
        // child's own.
        handle.0.send(file_event("src/b.rs")).unwrap();
        answer_loop_unit_ended(&mut subagents, chrono::Duration::zero()).await;
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(
            spawn_within(&mut subagents, Duration::from_millis(500))
                .await
                .is_none(),
            "a change inside the end grace must not fire its task"
        );
        // Past the grace, a change fires again.
        backdate_file_run(
            &resources,
            &id,
            chrono::Duration::zero(),
            Some(FILE_RUN_END_GRACE),
        )
        .await;
        handle.0.send(file_event("src/c.rs")).unwrap();
        let spawned = spawn_within(&mut subagents, MUST_ARRIVE)
            .await
            .expect("a change after the child ended fires");
        assert_eq!(
            spawned.runtime_overrides.run.unwrap().changed_paths,
            ["src/a.rs", "src/b.rs", "src/c.rs"],
            "the change made while the child ran rides along (R-433, point 2)"
        );
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_coordinator_is_not_asked_again_for_every_change() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        // The coordinator never answers whether the child still runs: the change waits its 2 s and is ignored.
        handle.0.send(file_event("src/b.rs")).unwrap();
        let SubagentEvent::LoopUnitActive(_unanswered) = next_event(&mut subagents).await else {
            panic!("expected loop-unit-active query");
        };
        // The next change does not wait on the coordinator again.
        handle.0.send(file_event("src/c.rs")).unwrap();
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(
            subagents.try_recv().is_err(),
            "an unknown answer is remembered, not asked again for every change"
        );
        assert!(notifications.try_recv().is_err(), "nothing fires");
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_coordinator_is_asked_again_once_its_hold_ends() {
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        let task = trusted_file_task(&resources, false).await;
        let id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create { task, reply })
            .unwrap();
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        handle.0.send(file_event("src/a.rs")).unwrap();
        let _ = next_subagent_spawn(&mut subagents).await;
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskFired);
        backdate_last_fire(&resources, &id, chrono::Duration::minutes(2)).await;
        handle.0.send(file_event("src/b.rs")).unwrap();
        let SubagentEvent::LoopUnitActive(_unanswered) = next_event(&mut subagents).await else {
            panic!("expected loop-unit-active query");
        };
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        // Inside the hold a change does not ask.
        handle.0.send(file_event("src/b.rs")).unwrap();
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(subagents.try_recv().is_err(), "no query inside the hold");
        {
            let mut resources = resources.lock().await;
            let run = resources
                .get_or_default::<FileFires>()
                .runs
                .get_mut(&id)
                .expect("a file run");
            run.unknown_until = run.unknown_until.map(|until| until - FILE_RUN_UNKNOWN_HOLD);
        }
        // Past the hold the coordinator is asked again, and its answer counts.
        handle.0.send(file_event("src/c.rs")).unwrap();
        answer_loop_unit_active(&mut subagents, true).await;
        let (reply, snapshot) = tokio::sync::oneshot::channel();
        handle.0.send(SchedulerCommand::List { reply }).unwrap();
        snapshot.await.unwrap();
        assert!(notifications.try_recv().is_err(), "the child still runs");
        cancel.cancel();
    }

    #[tokio::test]
    async fn background_file_fire_carries_bounded_paths_in_run_ref() {
        use super::super::types::SchedulerFolderTrust;
        use crate::types::resources::Cwd;
        let (handle, cancel, mut notifications, mut subagents, resources) =
            make_test_actor_with_subagents_at(0);
        {
            let mut resources = resources.lock().await;
            resources.insert(Cwd("/repo".into()));
            resources.insert(SchedulerFolderTrust(|_| true));
        }
        let mut task = ScheduledTask::new(0, "check".into(), true, false);
        task.on_files = vec!["src/**".into()];
        let task_id = task.id.clone();
        let (reply, result) = tokio::sync::oneshot::channel();
        assert!(
            handle
                .0
                .send(SchedulerCommand::Create { task, reply })
                .is_ok()
        );
        result.await.unwrap().unwrap();
        let _ = notification!(next_event(&mut notifications).await, ScheduledTaskCreated);
        let paths = (0..55)
            .map(|i| PathBuf::from(format!("src/{i:02}.rs")))
            .collect();
        assert!(
            handle
                .0
                .send(SchedulerCommand::Event {
                    paths,
                    seen: Utc::now()
                })
                .is_ok()
        );
        let spawned = next_subagent_spawn(&mut subagents).await;
        let run = spawned.runtime_overrides.run.unwrap();
        assert_eq!(run.kind, RunKind::Automation);
        assert_eq!(run.id, task_id);
        assert_eq!(spawned.prompt, "check");
        assert_eq!(run.changed_paths.len(), 51);
        assert_eq!(run.changed_paths[0], "src/00.rs");
        assert_eq!(run.changed_paths[50], "and 5 more");
        cancel.cancel();
    }

    fn make_test_actor() -> (
        SchedulerHandle,
        CancellationToken,
        mpsc::UnboundedReceiver<ToolNotification>,
    ) {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        let shared = Arc::new(Mutex::new(resources));

        let (notif_handle, notif_rx) = auto_acknowledged_notifications();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();

        let actor = SchedulerActor {
            resources: shared,
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: cancel_token.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };

        tokio::spawn(actor.run());

        (SchedulerHandle(cmd_tx), cancel_token, notif_rx)
    }

    #[tokio::test]
    async fn create_and_list_task() {
        let (handle, cancel, _notif_rx) = make_test_actor();

        let task = ScheduledTask::new(300, "check deploy".into(), true, false);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task: task.clone(),
                reply: reply_tx,
            })
            .unwrap();
        let result = reply_rx.await.unwrap();
        assert!(result.is_ok());

        let (list_tx, list_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::List { reply: list_tx })
            .unwrap();
        let snapshot = list_rx.await.unwrap();
        assert_eq!(snapshot.version.revision(), 1);
        assert_eq!(snapshot.tasks.len(), 1);
        assert_eq!(snapshot.tasks[0].prompt, "check deploy");

        cancel.cancel();
    }

    #[tokio::test]
    async fn delete_task_existing_then_absent_is_truthful() {
        let (handle, cancel, _notif_rx) = make_test_actor();

        let task = ScheduledTask::new(300, "test".into(), true, false);
        let task_id = task.id.clone();

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();

        let (del_tx, del_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Delete {
                id: task_id.clone(),
                reply: del_tx,
            })
            .unwrap();
        let removed = del_rx.await.unwrap().unwrap();
        assert!(removed);
        assert!(!delete(&handle, &task_id).await.unwrap());

        let (list_tx, list_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::List { reply: list_tx })
            .unwrap();
        let tasks = list_rx.await.unwrap().tasks;
        assert!(tasks.is_empty());

        cancel.cancel();
    }

    #[tokio::test]
    async fn delete_nonexistent_returns_false() {
        let (handle, cancel, _notif_rx) = make_test_actor();

        let (del_tx, del_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Delete {
                id: "nonexistent".into(),
                reply: del_tx,
            })
            .unwrap();
        let removed = del_rx.await.unwrap().unwrap();
        assert!(!removed);

        cancel.cancel();
    }

    #[tokio::test]
    async fn max_task_limit_enforced() {
        let (handle, cancel, _notif_rx) = make_test_actor();

        for i in 0..MAX_SCHEDULED_TASKS {
            let task = ScheduledTask::new(300, format!("task {i}"), true, false);
            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
            handle
                .0
                .send(SchedulerCommand::Create {
                    task,
                    reply: reply_tx,
                })
                .unwrap();
            reply_rx.await.unwrap().unwrap();
        }

        let task = ScheduledTask::new(300, "one too many".into(), true, false);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        let result = reply_rx.await.unwrap();
        assert!(result.is_err());

        cancel.cancel();
    }

    #[tokio::test]
    async fn one_shot_boundary_rotates_generation_without_retrying() {
        let mut task = ScheduledTask::new(1, "due one-shot".into(), false, false);
        task.created_at = Utc::now() - chrono::Duration::seconds(10);
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], u64::MAX - 1);
        let old_generation = actor.clock.snapshot().generation();

        actor.fire_next_task().await;

        let fired = notification!(notifications.try_recv().unwrap(), ScheduledTaskFired);
        let removed = notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved);
        assert_ne!(fired.generation, old_generation);
        assert_eq!(removed.generation, fired.generation);
        assert_eq!((fired.revision, removed.revision), (1, 2));
    }

    #[tokio::test]
    async fn expired_task_and_explicit_delete_rotate_at_boundary() {
        let mut expired = ScheduledTask::new(300, "expired".into(), true, false);
        expired.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        expired.created_at = Utc::now() - chrono::Duration::seconds(600);
        let mut deleted = ScheduledTask::new(300, "delete me".into(), true, false);
        deleted.id = "delete-me".into();
        let (mut actor, mut notifications) = make_boundary_actor(vec![expired, deleted], u64::MAX);

        actor.fire_next_task().await;
        let expired = notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved);
        assert_eq!(expired.revision, 1);
        assert_eq!(expired.reason, ScheduledTaskRemovedReason::Expired);

        actor.clock = SchedulerClock::at_revision_for_test(u64::MAX);
        let (acknowledged, mut deliveries) = ToolNotificationHandle::acknowledged_channel();
        actor.notification_handle =
            ToolNotificationHandle::tee(vec![actor.notification_handle.clone(), acknowledged]);
        let (reply, response) = tokio::sync::oneshot::channel();
        let delete = actor.handle_command(SchedulerCommand::Delete {
            id: "delete-me".into(),
            reply,
        });
        tokio::pin!(delete);
        let delivery = tokio::select! {
            _ = &mut delete => panic!("delete must wait for acknowledgement"),
            delivery = tokio::time::timeout(MUST_ARRIVE, deliveries.recv()) => {
                delivery.unwrap().unwrap()
            },
        };
        delivery.acknowledgement.unwrap().send(Ok(())).unwrap();
        tokio::time::timeout(MUST_ARRIVE, delete).await.unwrap();
        assert!(
            tokio::time::timeout(MUST_ARRIVE, response)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        );
        let deleted = notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved);
        assert_eq!(deleted.revision, 1);
        assert_eq!(deleted.reason, ScheduledTaskRemovedReason::Deleted);
    }

    /// A recurring task whose interval stretches past the TTL must still expire at `expires_at`:
    /// the actor wakes on min(next_fire_at, expires_at), so an interval longer than the TTL
    /// cannot delay the expiry to its first fire.
    #[tokio::test]
    async fn expiry_fires_at_ttl_when_interval_outlives_it() {
        let mut task = ScheduledTask::new(8 * 86_400, "interval outlives ttl".into(), true, false);
        task.id = "slow-loop".into();
        task.created_at = Utc::now() - chrono::Duration::seconds(10);
        task.expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
        let (mut actor, mut notifications) = make_boundary_actor(vec![task], 0);

        assert_eq!(actor.compute_next_fire_delay().await, Duration::ZERO);

        actor.fire_next_task().await;
        let removed = notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved);
        assert_eq!(removed.task_id, "slow-loop");
        assert_eq!(removed.reason, ScheduledTaskRemovedReason::Expired);
        let res = actor.resources.lock().await;
        let state = res.get::<State<SchedulerState>>().unwrap();
        assert!(state.tasks.is_empty(), "expired task must be removed");
    }

    #[tokio::test]
    async fn create_and_update_rotate_at_boundary() {
        let (mut actor, mut notifications) = make_boundary_actor(Vec::new(), u64::MAX);
        let task = ScheduledTask::new(300, "create".into(), true, false);
        let task_id = task.id.clone();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .await;
        reply_rx.await.unwrap().unwrap();
        let created = notification!(notifications.try_recv().unwrap(), ScheduledTaskCreated);
        assert_eq!(created.revision, 1);

        actor.clock = SchedulerClock::at_revision_for_test(u64::MAX);
        let (reply, _) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Update {
                id: task_id,
                prompt: Some("updated".into()),
                trigger: None,
                reply,
            })
            .await;
        let updated = notification!(notifications.try_recv().unwrap(), ScheduledTaskCreated);
        assert_eq!(updated.revision, 1);
    }

    #[tokio::test]
    async fn shutdown_rotates_once_for_fifo_batch() {
        let mut first = ScheduledTask::new(300, "first".into(), true, false);
        first.id = "first".into();
        let mut second = ScheduledTask::new(300, "second".into(), true, false);
        second.id = "second".into();
        let (actor, mut notifications) = make_boundary_actor(vec![first, second], u64::MAX - 1);
        let old_generation = actor.clock.snapshot().generation();
        actor.cancel_token.cancel();

        actor.run().await;

        for id in ["first", "second"] {
            let created = notification!(notifications.try_recv().unwrap(), ScheduledTaskCreated);
            assert_eq!(
                (
                    created.task_id.as_str(),
                    created.generation.as_str(),
                    created.revision
                ),
                (id, old_generation.as_str(), u64::MAX - 1)
            );
        }
        let first = notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved);
        let second = notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved);
        assert_eq!((first.task_id.as_str(), first.revision), ("first", 1));
        assert_eq!((second.task_id.as_str(), second.revision), ("second", 2));
        assert_eq!(first.reason, ScheduledTaskRemovedReason::Shutdown);
        assert_eq!(second.reason, ScheduledTaskRemovedReason::Shutdown);
        assert_eq!(first.generation, second.generation);
        assert_ne!(first.generation, old_generation);
    }

    /// A plain (non-durable) recurring `/loop` must survive a process restart: persisted with
    /// the session resources, then re-announced and re-armed by the next process's actor.
    #[tokio::test]
    async fn recurring_task_survives_restart_and_rearms() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");

        // "First process": a due, non-durable recurring task exists; persist
        // the resources the way the tool bridge does after a tool call.
        let persistence = Arc::new(crate::persistence::ResourcesPersistence::new_at(
            path.clone(),
        ));
        let mut task = ScheduledTask::new(1, "babysit the pipeline".into(), true, false);
        task.id = "loop-1".into();
        task.created_at = Utc::now() - chrono::Duration::seconds(10);
        task.foreground = true;
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.get_or_default::<State<SchedulerState>>().tasks = vec![task];
        persistence.save(&resources);
        persistence.flush().await;
        drop(resources); // process dies

        // "Second process": fresh resources restored from disk re-arm the loop.
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        assert!(
            crate::persistence::ResourcesPersistence::new_at(path).load(&mut resources),
            "persisted scheduler state must load on restart"
        );
        let shared = Arc::new(Mutex::new(resources));
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();
        tokio::spawn(
            SchedulerActor {
                resources: shared,
                resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
                notification_handle: notif_handle,
                cmd_rx,
                cancel_token: cancel_token.clone(),
                clock: SchedulerClock::new(),
                pending_removal: None,
                blocked_expiries: HashSet::new(),
                loop_spawn_cancel: None,
            }
            .run(),
        );

        let announced = notification!(next_event(&mut notif_rx).await, ScheduledTaskCreated);
        assert_eq!(announced.task_id, "loop-1", "restored loop is re-announced");
        let fired = notification!(next_event(&mut notif_rx).await, ScheduledTaskFired);
        assert_eq!(fired.task_id, "loop-1", "overdue restored loop fires");
        cancel_token.cancel();
    }

    /// RS3: two schedulers, each over its own copy of one state file, fire a due instance once; schedulers that persist
    /// nothing are not keyed and each fire it (1.0.38).
    #[tokio::test]
    async fn fire_instance_is_admitted_once_per_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");
        // A persisted scheduler needs a live scope to fire or expire (`is_dead`).
        let _scope = SchedulerScope::register(&path);
        let mut task = ScheduledTask::new(60, "rs3".into(), true, false);
        task.foreground = true;
        task.created_at = Utc::now() - chrono::Duration::seconds(61);
        let fires = |keyed: bool| {
            let (path, task) = (path.clone(), task.clone());
            async move {
                let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
                for _ in 0..2 {
                    let mut resources = Resources::new();
                    resources.register_state::<SchedulerState>();
                    resources.get_or_default::<State<SchedulerState>>().tasks = vec![task.clone()];
                    let persistence = if keyed {
                        crate::persistence::ResourcesPersistence::new_at(path.clone())
                    } else {
                        crate::persistence::ResourcesPersistence::noop()
                    };
                    let mut actor = SchedulerActor {
                        resources: Arc::new(Mutex::new(resources)),
                        resources_persistence: Arc::new(persistence),
                        notification_handle: notif_handle.clone(),
                        cmd_rx: mpsc::unbounded_channel().1,
                        cancel_token: CancellationToken::new(),
                        clock: SchedulerClock::new(),
                        pending_removal: None,
                        blocked_expiries: HashSet::new(),
                        loop_spawn_cancel: None,
                    };
                    actor.fire_next_task().await;
                }
                let mut fired = 0;
                while let Ok(event) = notif_rx.try_recv() {
                    fired += usize::from(matches!(event, ToolNotification::ScheduledTaskFired(_)));
                }
                fired
            }
        };
        assert_eq!(
            fires(true).await,
            1,
            "a second scheduler over the same file fired the same instance"
        );
        assert_eq!(
            fires(false).await,
            2,
            "an unkeyed scheduler changed behaviour"
        );
    }

    /// A non-durable expiry must persist the task's absence, otherwise every restart resurrects
    /// the task, re-expires it, and stacks a duplicate expiry record in the session transcript.
    #[tokio::test]
    async fn non_durable_expiry_persists_task_absence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");
        // A persisted scheduler needs a live scope to fire or expire (`is_dead`).
        let _scope = SchedulerScope::register(&path);
        let persistence = Arc::new(crate::persistence::ResourcesPersistence::new_at(
            path.clone(),
        ));

        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.get_or_default::<State<SchedulerState>>().tasks =
            vec![expired_task("stale-loop", false)];
        persistence.save(&resources);
        persistence.flush().await;

        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut actor = SchedulerActor {
            resources: Arc::new(Mutex::new(resources)),
            resources_persistence: persistence.clone(),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: CancellationToken::new(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };
        actor.fire_next_task().await;
        persistence.flush().await;

        let removed = notification!(next_event(&mut notif_rx).await, ScheduledTaskRemoved);
        assert_eq!(removed.reason, ScheduledTaskRemovedReason::Expired);
        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            persisted["state"]["fuigo_build.Scheduler"]["tasks"],
            serde_json::json!([]),
            "expired task must not survive on disk"
        );
    }

    /// Box B8: a fire is saved with the session state, so a scheduler restored from the state file counts the loop from
    /// its last fire instead of firing at once. Before B5 `last_fired_at` lived only in memory until a later tool call.
    #[tokio::test]
    async fn f5b5_a_fire_is_persisted_so_a_restored_loop_counts_from_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");
        let _scope = SchedulerScope::register(&path);
        let persistence = Arc::new(crate::persistence::ResourcesPersistence::new_at(
            path.clone(),
        ));
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        let mut task = ScheduledTask::new(3600, "hourly".into(), true, false);
        task.created_at = Utc::now() - chrono::Duration::seconds(3601);
        task.expires_at = None;
        resources.get_or_default::<State<SchedulerState>>().tasks = vec![task];
        persistence.save(&resources);
        persistence.flush().await;

        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let mut actor = SchedulerActor {
            resources: Arc::new(Mutex::new(resources)),
            resources_persistence: persistence.clone(),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: CancellationToken::new(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };
        let before = Utc::now();
        actor.fire_next_task().await;
        let fired = notification!(next_event(&mut notif_rx).await, ScheduledTaskFired);
        assert!(fired.next_fire_at.is_some(), "fixture: a recurring fire");
        persistence.flush().await;

        let mut restored = Resources::new();
        restored.register_state::<SchedulerState>();
        assert!(
            crate::persistence::ResourcesPersistence::new_at(path).load(&mut restored),
            "the state file loads"
        );
        let task = &restored.get_or_default::<State<SchedulerState>>().tasks[0];
        assert!(
            task.last_fired_at.is_some_and(|at| at >= before),
            "the fire was not persisted: {:?}",
            task.last_fired_at
        );
        assert!(
            task.next_fire_at().unwrap() > Utc::now() + chrono::Duration::seconds(3500),
            "the restored loop is due at {} instead of an interval after its last fire",
            task.next_fire_at().unwrap()
        );
    }

    #[tokio::test]
    async fn recurring_task_fires_repeatedly_without_external_clear() {
        let (handle, cancel, mut notif_rx) = make_test_actor();

        let mut task = ScheduledTask::new(1, "recurring".into(), true, false);
        task.created_at = chrono::Utc::now() - chrono::Duration::seconds(10);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();

        // Drain ScheduledTaskCreated.
        let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
            .await
            .expect("created")
            .expect("channel open");
        assert!(matches!(notif, ToolNotification::ScheduledTaskCreated(_)));

        // First fire.
        let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
            .await
            .expect("first fire")
            .expect("channel open");
        assert!(matches!(notif, ToolNotification::ScheduledTaskFired(_)));

        // The task re-fires purely from `next_fire_at` rescheduling, with no
        // in-flight guard to clear.
        let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
            .await
            .expect("second fire")
            .expect("channel open");
        assert!(matches!(notif, ToolNotification::ScheduledTaskFired(_)));

        cancel.cancel();
    }

    #[tokio::test]
    async fn announces_existing_tasks_on_startup() {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();

        // Simulate session restore: scheduler state already contains two
        // recurring tasks before the actor spawns. Both intervals are far
        // enough in the future that neither will fire during the test.
        let state = resources.get_or_default::<State<SchedulerState>>();
        let mut task_a = ScheduledTask::new(300, "task A".into(), true, false);
        task_a.id = "restored-A".to_string();
        state.tasks.push(task_a);
        let mut task_b = ScheduledTask::new(600, "task B".into(), true, false);
        task_b.id = "restored-B".to_string();
        state.tasks.push(task_b);

        let shared = Arc::new(Mutex::new(resources));
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();

        let actor = SchedulerActor {
            resources: shared,
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: cancel_token.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };

        tokio::spawn(actor.run());

        // The first two events on the channel must be ScheduledTaskCreated
        // for the two restored tasks, in insertion order.
        let n1 = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
            .await
            .expect("first notification")
            .expect("channel open");
        let n2 = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
            .await
            .expect("second notification")
            .expect("channel open");

        let ToolNotification::ScheduledTaskCreated(c1) = n1 else {
            panic!("expected ScheduledTaskCreated, got {n1:?}");
        };
        let ToolNotification::ScheduledTaskCreated(c2) = n2 else {
            panic!("expected ScheduledTaskCreated, got {n2:?}");
        };

        assert_eq!(c1.task_id, "restored-A");
        assert_eq!(c1.prompt, "task A");
        assert_eq!(c1.human_schedule, "every 5 minutes");
        assert!(c1.next_fire_at.is_some());

        assert_eq!(c2.task_id, "restored-B");
        assert_eq!(c2.prompt, "task B");
        assert_eq!(c2.human_schedule, "every 10 minutes");
        assert!(c2.next_fire_at.is_some());
        assert_eq!(c1.generation, c2.generation);
        assert_eq!((c1.revision, c2.revision), (0, 0));

        // No further events should arrive within a short window: tasks are
        // not yet due and no commands are in flight.
        let extra = tokio::time::timeout(Duration::from_millis(150), notif_rx.recv()).await;
        assert!(
            extra.is_err(),
            "no further notifications expected, got {:?}",
            extra.ok()
        );

        cancel_token.cancel();
    }

    #[tokio::test]
    async fn announces_no_tasks_when_state_empty() {
        let (_handle, cancel, mut notif_rx) = make_test_actor();

        // Brand-new session: state.tasks is empty, the re-announce step must
        // be a silent no-op.
        let result = tokio::time::timeout(Duration::from_millis(150), notif_rx.recv()).await;
        assert!(
            result.is_err(),
            "expected no notifications, got {:?}",
            result.ok()
        );

        cancel.cancel();
    }

    #[tokio::test]
    async fn legacy_one_shot_fires_via_normal_loop_and_is_removed() {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();

        let state = resources.get_or_default::<State<SchedulerState>>();
        let mut task = ScheduledTask::new(1, "legacy one-shot".into(), false, false);
        task.id = "legacy-1".to_string();
        task.created_at = chrono::Utc::now() - chrono::Duration::seconds(60);
        state.tasks.push(task);

        let shared = Arc::new(Mutex::new(resources));
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();

        let actor = SchedulerActor {
            resources: shared.clone(),
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: cancel_token.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };
        tokio::spawn(actor.run());

        let mut kinds = Vec::new();
        for _ in 0..2 {
            let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
                .await
                .expect("notification")
                .expect("channel open");
            kinds.push(match notif {
                ToolNotification::ScheduledTaskCreated(_) => "created",
                ToolNotification::ScheduledTaskFired(_) => "fired",
                ToolNotification::ScheduledTaskRemoved(removed) => {
                    assert_eq!(removed.reason, ScheduledTaskRemovedReason::Completed);
                    "removed"
                }
                _ => "other",
            });
        }
        assert_eq!(kinds, vec!["fired", "removed"]);

        let res = shared.lock().await;
        let remaining = res
            .get::<State<SchedulerState>>()
            .map(|s| s.tasks.len())
            .unwrap_or(0);
        assert_eq!(remaining, 0, "legacy one-shot removed after firing");
        cancel_token.cancel();
    }

    #[tokio::test]
    async fn update_patches_in_place_preserving_identity_and_phase() {
        let (handle, cancel, _notif_rx) = make_test_actor();

        let task = ScheduledTask::new(300, "check deploy".into(), true, false);
        let task_id = task.id.clone();
        let created_at = task.created_at;
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id.clone(),
                prompt: None,
                trigger: Some(super::super::types::ScheduleTrigger::Interval(600)),
                reply: up_tx,
            })
            .unwrap();
        let (updated, _) = up_rx.await.unwrap().unwrap();
        assert_eq!(updated.id, task_id, "identity preserved");
        assert_eq!(updated.interval_secs, 600);
        assert_eq!(updated.prompt, "check deploy");
        assert_eq!(updated.created_at, created_at, "phase anchor preserved");
        assert!(updated.last_fired_at.is_none());

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id.clone(),
                prompt: Some("check rollback".into()),
                trigger: None,
                reply: up_tx,
            })
            .unwrap();
        let (updated, _) = up_rx.await.unwrap().unwrap();
        assert_eq!(updated.interval_secs, 600);
        assert_eq!(updated.prompt, "check rollback");

        let (list_tx, list_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::List { reply: list_tx })
            .unwrap();
        assert_eq!(list_rx.await.unwrap().tasks.len(), 1);

        cancel.cancel();
    }

    #[tokio::test]
    async fn update_shrinking_interval_never_fires_immediately() {
        let (handle, cancel, mut notif_rx) = make_test_actor();

        let mut task = ScheduledTask::new(3600, "check deploy".into(), true, false);
        task.created_at = chrono::Utc::now() - chrono::Duration::seconds(600);
        let task_id = task.id.clone();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id,
                prompt: None,
                trigger: Some(super::super::types::ScheduleTrigger::Interval(60)),
                reply: up_tx,
            })
            .unwrap();
        let (updated, _) = up_rx.await.unwrap().unwrap();
        assert!(
            updated.next_fire_at().unwrap() > chrono::Utc::now(),
            "an update must never leave the task immediately due"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(100), notif_rx.recv()).await {
                Ok(Some(ToolNotification::ScheduledTaskFired(_))) => {
                    panic!("update must not trigger a fire");
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }

        cancel.cancel();
    }

    #[tokio::test]
    async fn update_unknown_id_errors_and_never_creates() {
        let (handle, cancel, _notif_rx) = make_test_actor();

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: "nonexistent".into(),
                prompt: Some("new prompt".into()),
                trigger: Some(super::super::types::ScheduleTrigger::Interval(300)),
                reply: up_tx,
            })
            .unwrap();
        let result = up_rx.await.unwrap();
        assert!(matches!(result, Err(SchedulerError::TaskNotFound(_))));

        let (list_tx, list_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::List { reply: list_tx })
            .unwrap();
        assert!(
            list_rx.await.unwrap().tasks.is_empty(),
            "a failed update must not fall back to creating a task"
        );

        cancel.cancel();
    }

    #[tokio::test]
    async fn update_emits_created_notification_as_upsert() {
        let (handle, cancel, mut notif_rx) = make_test_actor();

        let task = ScheduledTask::new(300, "check deploy".into(), true, false);
        let task_id = task.id.clone();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), notif_rx.recv()).await;

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id.clone(),
                prompt: Some("check rollback".into()),
                trigger: None,
                reply: up_tx,
            })
            .unwrap();
        up_rx.await.unwrap().unwrap();

        let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
            .await
            .expect("upsert notification")
            .expect("channel open");
        let ToolNotification::ScheduledTaskCreated(created) = notif else {
            panic!("expected ScheduledTaskCreated upsert, got {notif:?}");
        };
        assert_eq!(created.task_id, task_id, "same chip identity");
        assert_eq!(created.prompt, "check rollback");

        cancel.cancel();
    }

    #[tokio::test]
    async fn cancel_sends_removed_for_remaining_tasks_without_draining_state() {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();

        let state = resources.get_or_default::<State<SchedulerState>>();
        let mut task_a = ScheduledTask::new(300, "task A".into(), true, false);
        task_a.id = "cancel-A".to_string();
        state.tasks.push(task_a);
        let mut task_b = ScheduledTask::new(600, "task B".into(), true, false);
        task_b.id = "cancel-B".to_string();
        state.tasks.push(task_b);

        let shared = Arc::new(Mutex::new(resources));
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();

        let actor = SchedulerActor {
            resources: shared.clone(),
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: cancel_token.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };

        let handle = tokio::spawn(actor.run());

        // Drain the ScheduledTaskCreated announcements.
        let _ = tokio::time::timeout(Duration::from_secs(2), notif_rx.recv()).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), notif_rx.recv()).await;

        cancel_token.cancel();
        handle.await.expect("actor should complete");

        // Collect all ScheduledTaskRemoved notifications.
        let mut removed_ids = Vec::new();
        while let Ok(notif) = notif_rx.try_recv() {
            if let ToolNotification::ScheduledTaskRemoved(r) = notif {
                removed_ids.push(r.task_id);
            }
        }
        removed_ids.sort();
        assert_eq!(removed_ids, vec!["cancel-A", "cancel-B"]);
        assert_eq!(
            shared
                .lock()
                .await
                .get::<State<SchedulerState>>()
                .unwrap()
                .tasks
                .len(),
            2
        );
    }

    fn make_test_actor_with_subagents_at(
        revision: u64,
    ) -> (
        SchedulerHandle,
        CancellationToken,
        mpsc::UnboundedReceiver<ToolNotification>,
        mpsc::UnboundedReceiver<SubagentEvent>,
        SharedResources,
    ) {
        let (subagent_tx, subagent_rx) = mpsc::unbounded_channel();
        let (handle, cancel_token, notif_rx, shared) =
            make_test_actor_over(revision, SubagentEventSender(subagent_tx));
        (handle, cancel_token, notif_rx, subagent_rx, shared)
    }

    /// A scheduler whose subagent events go to `subagents`: a channel the test answers, or a real coordinator.
    fn make_test_actor_over(
        revision: u64,
        subagents: SubagentEventSender,
    ) -> (
        SchedulerHandle,
        CancellationToken,
        mpsc::UnboundedReceiver<ToolNotification>,
        SharedResources,
    ) {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.insert(subagents);
        resources.insert(
            crate::implementations::fuigo_build::task::types::SessionIdResource(
                "parent-session".to_string(),
            ),
        );
        let shared = Arc::new(Mutex::new(resources));

        let (notif_handle, notif_rx) = auto_acknowledged_notifications();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();

        let actor = SchedulerActor {
            resources: shared.clone(),
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: cancel_token.clone(),
            clock: SchedulerClock::at_revision_for_test(revision),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };
        tokio::spawn(actor.run());

        (SchedulerHandle(cmd_tx), cancel_token, notif_rx, shared)
    }

    fn make_test_actor_with_subagents() -> (
        SchedulerHandle,
        CancellationToken,
        mpsc::UnboundedReceiver<ToolNotification>,
        mpsc::UnboundedReceiver<SubagentEvent>,
    ) {
        let (handle, cancel, notifications, subagents, _) = make_test_actor_with_subagents_at(0);
        (handle, cancel, notifications, subagents)
    }

    async fn create_due_task(handle: &SchedulerHandle, prompt: &str, foreground: bool) -> String {
        let mut task = ScheduledTask::new(1, prompt.into(), true, false);
        task.foreground = foreground;
        task.created_at = chrono::Utc::now() - chrono::Duration::seconds(10);
        let task_id = task.id.clone();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();
        task_id
    }

    async fn next_event<T>(rx: &mut mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(MUST_ARRIVE, rx.recv())
            .await
            .expect("event timeout")
            .expect("channel closed")
    }

    fn subagent_snapshot(
        subagent_id: &str,
        status: SubagentSnapshotStatus,
    ) -> crate::implementations::fuigo_build::task::types::SubagentSnapshot {
        crate::implementations::fuigo_build::task::types::SubagentSnapshot {
            subagent_id: subagent_id.into(),
            description: "loop: watch ci".into(),
            subagent_type: "general-purpose".into(),
            status,
            started_at_epoch_ms: 0,
            duration_ms: 100,
            persona: None,
        }
    }

    async fn answer_subagent_query(
        rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
        subagent_id: &str,
        status: SubagentSnapshotStatus,
    ) {
        let SubagentEvent::Query(query) = next_event(rx).await else {
            panic!("expected subagent query");
        };
        assert_eq!(query.subagent_id, subagent_id);
        assert!(!query.block);
        query
            .respond_to
            .send(Some(subagent_snapshot(subagent_id, status)))
            .unwrap();
    }

    /// The next spawn, answering "no live child" to the coordinator query every background fire makes first.
    async fn next_spawn_event(
        rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
    ) -> SubagentSpawnRequest {
        loop {
            match next_event(rx).await {
                SubagentEvent::LoopUnitActive(req) => {
                    req.respond_to
                        .send(LoopUnitState::Idle { last_ended: None })
                        .unwrap();
                }
                SubagentEvent::Spawn(spawn) => return spawn,
                _ => panic!("expected subagent spawn"),
            }
        }
    }

    async fn next_subagent_spawn(
        rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
    ) -> Box<SubagentRequest> {
        next_spawn_event(rx).await.request
    }

    async fn answer_loop_unit_active(
        rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
        active: bool,
    ) {
        let state = if active {
            LoopUnitState::Active
        } else {
            LoopUnitState::Idle { last_ended: None }
        };
        answer_loop_unit(rx, state).await;
    }

    /// Answers that no child of the task runs, the last one having ended `ago`.
    async fn answer_loop_unit_ended(
        rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
        ago: chrono::Duration,
    ) {
        let last_ended = Some(chrono::Utc::now() - ago);
        answer_loop_unit(rx, LoopUnitState::Idle { last_ended }).await;
    }

    async fn answer_loop_unit(
        rx: &mut mpsc::UnboundedReceiver<SubagentEvent>,
        state: LoopUnitState,
    ) {
        let SubagentEvent::LoopUnitActive(req) = next_event(rx).await else {
            panic!("expected loop-unit-active query");
        };
        req.respond_to.send(state).unwrap();
    }

    #[tokio::test]
    async fn background_fire_spawns_loop_subagent() {
        let (handle, cancel, mut notif_rx, mut subagent_rx) = make_test_actor_with_subagents();
        let task_id = create_due_task(&handle, "check deploy status", false).await;

        let request = next_spawn_event(&mut subagent_rx).await;
        assert!(request.run_in_background);
        assert!(request.surface_completion);
        assert!(request.parent_prompt_id.is_none());
        assert!(request.resume_from.is_none(), "first iteration is fresh");
        assert_eq!(request.subagent_type, "general-purpose");
        assert_eq!(request.parent_session_id, "parent-session");
        assert!(request.prompt.contains("check deploy status"));
        assert!(request.prompt.contains(&task_id));
        assert!(request.prompt.contains("short status"));
        assert_eq!(
            request.runtime_overrides.completion_output_cap,
            Some(LOOP_COMPLETION_OUTPUT_CAP)
        );
        assert_eq!(request.runtime_overrides.spawn_depth, Some(0));
        assert_eq!(
            request.runtime_overrides.run,
            Some(RunRef::new(RunKind::Scheduled, &task_id))
        );
        assert!(request.description.starts_with("loop: "));

        let mut fired_subagent_id = None;
        for _ in 0..4 {
            let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
                .await
                .expect("notification")
                .expect("channel open");
            if let ToolNotification::ScheduledTaskFired(f) = notif {
                fired_subagent_id = f.subagent_id;
                break;
            }
        }
        assert_eq!(fired_subagent_id.as_deref(), Some(request.id.as_str()));

        let (list_tx, list_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::List { reply: list_tx })
            .unwrap();
        let task = &list_rx.await.unwrap().tasks[0];
        assert_eq!(task.last_subagent_id.as_deref(), Some(request.id.as_str()));
        assert_eq!(task.iterations_since_fresh, 1);

        cancel.cancel();
    }

    #[tokio::test]
    async fn in_flight_iteration_skips_fire_then_resumes_chain() {
        let (handle, cancel, mut notif_rx, mut subagent_rx, resources) =
            make_test_actor_with_subagents_at(u64::MAX - 2);
        create_due_task(&handle, "watch ci", false).await;
        resources
            .lock()
            .await
            .get_or_default::<State<SchedulerState>>()
            .tasks[0]
            .last_fired_at = Some(Utc::now() - chrono::Duration::seconds(1));

        let first = next_subagent_spawn(&mut subagent_rx).await;
        let first_id = first.id.clone();
        let old_generation = loop {
            if let ToolNotification::ScheduledTaskFired(fired) = next_event(&mut notif_rx).await {
                assert_eq!(fired.revision, u64::MAX);
                break fired.generation;
            }
        };
        answer_subagent_query(
            &mut subagent_rx,
            &first_id,
            SubagentSnapshotStatus::Running {
                turn_count: 1,
                tool_call_count: 2,
                tokens_used: 0,
                context_window_tokens: 0,
                context_usage_pct: 0,
                tools_used: vec![],
                error_count: 0,
            },
        )
        .await;

        let skipped = notification!(next_event(&mut notif_rx).await, ScheduledTaskCreated);
        assert_eq!(
            (skipped.generation, skipped.revision),
            (old_generation.clone(), u64::MAX)
        );
        let (list_tx, list_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::List { reply: list_tx })
            .unwrap();
        let skipped_version = list_rx.await.unwrap().version;
        assert_eq!(skipped_version.generation(), old_generation);
        assert_eq!(skipped_version.revision(), u64::MAX);

        let SubagentEvent::Query(query2) = next_event(&mut subagent_rx).await else {
            panic!("expected completed query");
        };
        let completed = SubagentSnapshotStatus::Completed {
            output: "ci green".into(),
            tool_calls: 3,
            turns: 1,
            worktree_path: None,
        };
        query2
            .respond_to
            .send(Some(subagent_snapshot(&first_id, completed)))
            .unwrap();
        answer_loop_unit_active(&mut subagent_rx, false).await;
        resources
            .lock()
            .await
            .get_or_default::<State<SchedulerState>>()
            .tasks[0]
            .last_fired_at = Some(Utc::now() - chrono::Duration::seconds(1));
        let second = next_subagent_spawn(&mut subagent_rx).await;
        let fired = notification!(next_event(&mut notif_rx).await, ScheduledTaskFired);
        assert_ne!(fired.generation, old_generation);
        assert_eq!(fired.revision, 1);
        assert_eq!(second.resume_from.as_deref(), Some(first_id.as_str()));
        assert_ne!(second.id, first_id);

        cancel.cancel();
    }

    #[tokio::test]
    async fn prompt_update_resets_chain_interval_update_keeps_it() {
        let (handle, cancel, _notif_rx, mut subagent_rx) = make_test_actor_with_subagents();
        let task_id = create_due_task(&handle, "watch ci", false).await;
        let first = next_subagent_spawn(&mut subagent_rx).await;

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id.clone(),
                prompt: None,
                trigger: Some(super::super::types::ScheduleTrigger::Interval(3600)),
                reply: up_tx,
            })
            .unwrap();
        let (updated, _) = up_rx.await.unwrap().unwrap();
        assert_eq!(updated.last_subagent_id.as_deref(), Some(first.id.as_str()));
        assert_eq!(updated.iterations_since_fresh, 1);

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id,
                prompt: Some("watch deploys instead".into()),
                trigger: None,
                reply: up_tx,
            })
            .unwrap();
        let (updated, _) = up_rx.await.unwrap().unwrap();
        assert_eq!(updated.last_subagent_id.as_deref(), Some(first.id.as_str()));
        assert!(updated.chain_reset_pending);
        assert_eq!(updated.iterations_since_fresh, 0);

        cancel.cancel();
    }

    #[tokio::test]
    async fn prompt_update_keeps_in_flight_guard_then_spawns_fresh() {
        let (handle, cancel, _notif_rx, mut subagent_rx) = make_test_actor_with_subagents();
        let task_id = create_due_task(&handle, "watch ci", false).await;

        let first = next_spawn_event(&mut subagent_rx).await;
        let first_id = first.id.clone();

        // Patch the prompt while iteration 1 is still running.
        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id,
                prompt: Some("watch deploys instead".into()),
                trigger: None,
                reply: up_tx,
            })
            .unwrap();
        up_rx.await.unwrap().unwrap();

        // Next tick still queries the old iteration; Running must skip.
        let SubagentEvent::Query(q1) = next_event(&mut subagent_rx).await else {
            panic!("expected Query after prompt update");
        };
        assert_eq!(q1.subagent_id, first_id, "guard queries the kept anchor");
        let _ = q1.respond_to.send(Some(
            crate::implementations::fuigo_build::task::types::SubagentSnapshot {
                subagent_id: first_id.clone(),
                description: "loop: watch ci".into(),
                subagent_type: "general-purpose".into(),
                status: SubagentSnapshotStatus::Running {
                    turn_count: 1,
                    tool_call_count: 1,
                    tokens_used: 0,
                    context_window_tokens: 0,
                    context_usage_pct: 0,
                    tools_used: vec![],
                    error_count: 0,
                },
                started_at_epoch_ms: 0,
                duration_ms: 100,
                persona: None,
            },
        ));

        // Old iteration done: the following tick spawns the NEW job fresh —
        // no resume_from, and the framing carries no old-task output.
        let SubagentEvent::Query(q2) = next_event(&mut subagent_rx).await else {
            panic!("expected second Query, not a Spawn");
        };
        let _ = q2.respond_to.send(Some(
            crate::implementations::fuigo_build::task::types::SubagentSnapshot {
                subagent_id: first_id.clone(),
                description: "loop: watch ci".into(),
                subagent_type: "general-purpose".into(),
                status: SubagentSnapshotStatus::Completed {
                    output: "old task output".into(),
                    tool_calls: 1,
                    turns: 1,
                    worktree_path: None,
                },
                started_at_epoch_ms: 0,
                duration_ms: 100,
                persona: None,
            },
        ));
        answer_loop_unit_active(&mut subagent_rx, false).await;
        let SubagentEvent::Spawn(second) = next_event(&mut subagent_rx).await else {
            panic!("expected fresh Spawn after old iteration completed");
        };
        assert!(second.resume_from.is_none(), "prompt change spawns fresh");
        assert!(second.prompt.contains("watch deploys instead"));
        assert!(
            !second.prompt.contains("old task output"),
            "old task's output must not leak into the new job"
        );

        cancel.cancel();
    }

    #[tokio::test]
    async fn failed_spawn_resets_chain_state() {
        let (handle, cancel, _notif_rx, mut subagent_rx) = make_test_actor_with_subagents();
        // One-hour interval, backdated to fire exactly once: the assertion
        // window cannot be raced by a second fire re-pointing the anchor.
        let mut task = ScheduledTask::new(3600, "watch ci".into(), true, false);
        task.created_at = chrono::Utc::now() - chrono::Duration::seconds(3610);
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();

        let request = next_spawn_event(&mut subagent_rx).await;
        let spawned_id = request.id.clone();
        let _ = request.result_tx.send(
            crate::implementations::fuigo_build::task::types::SubagentResult {
                success: false,
                error: Some("worktree creation failed".into()),
                subagent_id: spawned_id.clone(),
                ..Default::default()
            },
        );

        // The watcher clears the anchor AND the fresh-chain counter so the
        // next fire starts clean.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let (list_tx, list_rx) = tokio::sync::oneshot::channel();
            handle
                .0
                .send(SchedulerCommand::List { reply: list_tx })
                .unwrap();
            let tasks = list_rx.await.unwrap().tasks;
            if tasks[0].last_subagent_id.is_none() {
                assert_eq!(tasks[0].iterations_since_fresh, 0);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "watcher did not reset chain state"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        cancel.cancel();
    }

    #[tokio::test]
    async fn spawn_send_failure_restores_pending_chain_reset() {
        let (handle, cancel, _notif_rx, mut subagent_rx) = make_test_actor_with_subagents();
        let task_id = create_due_task(&handle, "watch ci", false).await;

        let first = next_spawn_event(&mut subagent_rx).await;
        let first_id = first.id.clone();

        let (up_tx, up_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Update {
                id: task_id.clone(),
                prompt: Some("watch deploys instead".into()),
                trigger: None,
                reply: up_tx,
            })
            .unwrap();
        up_rx.await.unwrap().unwrap();

        // Coordinator gone: the next fire's guard query and spawn send both
        // fail, taking the rollback path.
        drop(subagent_rx);

        // Wait for the failed fire's rollback to land in state.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let (list_tx, list_rx) = tokio::sync::oneshot::channel();
            handle
                .0
                .send(SchedulerCommand::List { reply: list_tx })
                .unwrap();
            let task = list_rx.await.unwrap().tasks.remove(0);
            // The rollback restores the pre-fire snapshot exactly: old
            // anchor, pre-fire counter, and the still-pending reset.
            if task.last_subagent_id.as_deref() == Some(first_id.as_str())
                && task.chain_reset_pending
                && task.iterations_since_fresh == 0
                && task.last_fired_at.is_some()
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "rollback did not restore the full snapshot: {task:?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        cancel.cancel();
    }

    #[tokio::test]
    async fn background_loops_disabled_forces_legacy_path() {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        let (subagent_tx, mut subagent_rx) = mpsc::unbounded_channel();
        resources.insert(SubagentEventSender(subagent_tx));
        resources.insert(
            crate::implementations::fuigo_build::task::types::SessionIdResource(
                "parent-session".to_string(),
            ),
        );
        resources.insert(crate::types::resources::SchedulerBackgroundLoops(false));
        let shared = Arc::new(Mutex::new(resources));

        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();
        tokio::spawn(
            SchedulerActor {
                resources: shared,
                resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
                notification_handle: notif_handle,
                cmd_rx,
                cancel_token: cancel_token.clone(),
                clock: SchedulerClock::new(),
                pending_removal: None,
                blocked_expiries: HashSet::new(),
                loop_spawn_cancel: None,
            }
            .run(),
        );
        let handle = SchedulerHandle(cmd_tx);
        create_due_task(&handle, "watch ci", false).await;

        let mut fired = None;
        for _ in 0..4 {
            let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
                .await
                .expect("notification")
                .expect("channel open");
            if let ToolNotification::ScheduledTaskFired(f) = notif {
                fired = Some(f);
                break;
            }
        }
        assert!(
            fired.expect("fired notification").subagent_id.is_none(),
            "disabled config must take the legacy inject path"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), subagent_rx.recv())
                .await
                .is_err(),
            "disabled config must not touch the subagent coordinator"
        );

        cancel_token.cancel();
    }

    #[tokio::test]
    async fn foreground_task_fires_legacy_inject_path() {
        let (handle, cancel, mut notif_rx, mut subagent_rx) = make_test_actor_with_subagents();
        create_due_task(&handle, "needs main context", true).await;

        let mut fired = None;
        for _ in 0..4 {
            let notif = tokio::time::timeout(MUST_ARRIVE, notif_rx.recv())
                .await
                .expect("notification")
                .expect("channel open");
            if let ToolNotification::ScheduledTaskFired(f) = notif {
                fired = Some(f);
                break;
            }
        }
        let fired = fired.expect("fired notification");
        assert!(fired.subagent_id.is_none());

        assert!(
            tokio::time::timeout(Duration::from_millis(200), subagent_rx.recv())
                .await
                .is_err(),
            "foreground fire must not touch the subagent coordinator"
        );

        cancel.cancel();
    }

    const TEST_OP: u64 = 7;

    async fn set_paused(
        handle: &SchedulerHandle,
        paused: bool,
        fold_overdue: bool,
    ) -> Vec<FoldedFire> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::SetPaused {
                op: TEST_OP,
                paused,
                fold_overdue,
                reply,
                fold: None,
            })
            .unwrap();
        rx.await.unwrap().fires
    }

    /// Two-phase resume-with-fold: the listed fires and the commit sender (drop it to cancel the fold).
    async fn resume_folding(
        handle: &SchedulerHandle,
    ) -> (
        Vec<FoldedFire>,
        FoldId,
        tokio::sync::oneshot::Sender<FoldId>,
    ) {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let id = FoldId {
            op: TEST_OP,
            nonce: 1,
        };
        handle
            .0
            .send(SchedulerCommand::SetPaused {
                op: TEST_OP,
                paused: false,
                fold_overdue: true,
                reply,
                fold: Some(FoldTxn {
                    id,
                    commit: commit_rx,
                }),
            })
            .unwrap();
        let reply = rx.await.unwrap();
        assert_eq!(reply.id, Some(id));
        (reply.fires, id, commit_tx)
    }

    /// Create a task due `due_in` from now (`recurring`, `durable` as given).
    async fn create_task_shaped(
        handle: &SchedulerHandle,
        prompt: &str,
        recurring: bool,
        durable: bool,
        due_in: Duration,
    ) -> String {
        let mut task = ScheduledTask::new(60, prompt.into(), recurring, durable);
        task.foreground = true;
        task.created_at = chrono::Utc::now() - chrono::Duration::seconds(60)
            + chrono::Duration::from_std(due_in).unwrap();
        let task_id = task.id.clone();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();
        task_id
    }

    /// Astra r1 #7: a two-phase fold whose commit never comes changes nothing: the due fire runs as usual
    /// after the resume (it is never advanced without its reminder reaching the next turn).
    #[tokio::test]
    async fn folded_resume_without_commit_mutates_nothing() {
        let (handle, cancel, mut notif_rx, _subagent_rx) = make_test_actor_with_subagents();
        set_paused(&handle, true, false).await;
        let due = create_task_due_in(&handle, "fold me maybe", true, Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let (listed, _id, commit) = resume_folding(&handle).await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].task_id, due);
        drop(commit);
        assert!(
            fired_within(&mut notif_rx, MUST_ARRIVE).await,
            "an uncommitted fold must leave the fire to run"
        );
        cancel.cancel();
    }

    /// The committed two-phase fold folds what it listed; nothing fires after the resume.
    #[tokio::test]
    async fn folded_resume_with_commit_folds() {
        let (handle, cancel, mut notif_rx, _subagent_rx) = make_test_actor_with_subagents();
        set_paused(&handle, true, false).await;
        create_task_due_in(&handle, "fold me", true, Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let (listed, id, commit) = resume_folding(&handle).await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        commit.send(id).unwrap();
        assert!(
            !fired_within(&mut notif_rx, Duration::from_secs(2)).await,
            "a committed fold fired anyway"
        );
        cancel.cancel();
    }

    /// F3: a resume from an op that does not own the pause (a withdrawn park, after its replacement paused
    /// again) leaves the pause in place and folds nothing; the owning op's resume lifts it.
    #[tokio::test]
    async fn a_withdrawn_parks_resume_does_not_unpause_the_replacement_park() {
        let (handle, cancel, mut notif_rx, _subagent_rx) = make_test_actor_with_subagents();
        let pause = |op: u64, paused: bool| {
            let handle = handle.clone();
            async move {
                let (reply, rx) = tokio::sync::oneshot::channel();
                handle
                    .0
                    .send(SchedulerCommand::SetPaused {
                        op,
                        paused,
                        fold_overdue: false,
                        reply,
                        fold: None,
                    })
                    .unwrap();
                rx.await.unwrap();
            }
        };
        pause(1, true).await; // park P
        pause(2, true).await; // replacement park Q
        create_task_due_in(&handle, "held by Q", true, Duration::from_secs(1)).await;
        pause(1, false).await; // P's late resume
        assert!(
            !fired_within(&mut notif_rx, Duration::from_millis(2500)).await,
            "a withdrawn park's resume unpaused the replacement park"
        );
        pause(2, false).await;
        assert!(
            fired_within(&mut notif_rx, MUST_ARRIVE).await,
            "the owning op's resume must lift the pause"
        );
        cancel.cancel();
    }

    /// F6: a fold whose reply nobody receives (the caller gave up at its bound) waits for nothing and folds
    /// nothing, even if a commit with the right id arrives afterwards: the due fire runs as usual.
    #[tokio::test]
    async fn a_fold_reply_later_than_the_bound_advances_no_task() {
        let (handle, cancel, mut notif_rx, _subagent_rx) = make_test_actor_with_subagents();
        set_paused(&handle, true, false).await;
        create_task_due_in(&handle, "late reply", true, Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let (reply, rx) = tokio::sync::oneshot::channel();
        let (commit_tx, commit_rx) = tokio::sync::oneshot::channel();
        let id = FoldId { op: 9, nonce: 1 };
        drop(rx); // the caller's bound elapsed before the scheduler answered
        handle
            .0
            .send(SchedulerCommand::SetPaused {
                op: TEST_OP,
                paused: false,
                fold_overdue: true,
                reply,
                fold: Some(FoldTxn {
                    id,
                    commit: commit_rx,
                }),
            })
            .unwrap();
        let _ = commit_tx.send(id);
        assert!(
            fired_within(&mut notif_rx, MUST_ARRIVE).await,
            "a fold nobody heard about advanced the task"
        );
        cancel.cancel();
    }

    /// A commit for another fold transaction never folds this one.
    #[tokio::test]
    async fn a_commit_with_another_fold_id_is_ignored() {
        let (handle, cancel, mut notif_rx, _subagent_rx) = make_test_actor_with_subagents();
        set_paused(&handle, true, false).await;
        create_task_due_in(&handle, "wrong id", true, Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let (listed, id, commit) = resume_folding(&handle).await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        commit
            .send(FoldId {
                op: id.op,
                nonce: id.nonce + 1,
            })
            .unwrap();
        assert!(
            fired_within(&mut notif_rx, MUST_ARRIVE).await,
            "a commit with another id folded the task"
        );
        cancel.cancel();
    }

    /// Astra r1 #7: a durable one-shot that came due while parked is folded like any other one-shot.
    #[tokio::test]
    async fn folded_resume_folds_a_durable_one_shot() {
        let (handle, cancel, mut notif_rx, _subagent_rx) = make_test_actor_with_subagents();
        set_paused(&handle, true, false).await;
        let due =
            create_task_shaped(&handle, "durable once", false, true, Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let folded = set_paused(&handle, false, true).await;
        assert_eq!(
            folded.iter().map(|f| f.task_id.clone()).collect::<Vec<_>>(),
            vec![due]
        );
        assert!(
            !fired_within(&mut notif_rx, Duration::from_secs(2)).await,
            "a folded durable one-shot fired"
        );
        cancel.cancel();
    }

    /// Create a recurring task whose first fire is due `due_in` from now.
    async fn create_task_due_in(
        handle: &SchedulerHandle,
        prompt: &str,
        foreground: bool,
        due_in: Duration,
    ) -> String {
        let mut task = ScheduledTask::new(60, prompt.into(), true, false);
        task.foreground = foreground;
        task.created_at = chrono::Utc::now() - chrono::Duration::seconds(60)
            + chrono::Duration::from_std(due_in).unwrap();
        let task_id = task.id.clone();
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task,
                reply: reply_tx,
            })
            .unwrap();
        reply_rx.await.unwrap().unwrap();
        task_id
    }

    async fn fired_within(
        notif_rx: &mut mpsc::UnboundedReceiver<ToolNotification>,
        within: Duration,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + within;
        while let Ok(Some(notif)) = tokio::time::timeout_at(deadline, notif_rx.recv()).await {
            if matches!(notif, ToolNotification::ScheduledTaskFired(_)) {
                return true;
            }
        }
        false
    }

    /// P189: a timer due 1 s into a park does not fire in the next 3 s, in the foreground or as a loop
    /// subagent; resuming without folding lets it fire as usual.
    #[tokio::test]
    async fn paused_scheduler_defers_a_due_timer_until_resumed() {
        let (handle, cancel, mut notif_rx, mut subagent_rx) = make_test_actor_with_subagents();
        assert!(set_paused(&handle, true, false).await.is_empty());
        create_task_due_in(&handle, "fg tick", true, Duration::from_secs(1)).await;
        create_task_due_in(&handle, "bg tick", false, Duration::from_secs(1)).await;
        assert!(
            !fired_within(&mut notif_rx, Duration::from_secs(3)).await,
            "a paused scheduler fired"
        );
        assert!(
            subagent_rx.try_recv().is_err(),
            "a paused scheduler spawned a loop subagent"
        );
        assert!(set_paused(&handle, false, false).await.is_empty());
        assert!(
            fired_within(&mut notif_rx, MUST_ARRIVE).await,
            "resume must let the due timer fire"
        );
        cancel.cancel();
    }

    /// P189: resuming with `fold_overdue` returns the fires that came due while paused and advances them,
    /// so nothing fires right after the resume.
    #[tokio::test]
    async fn folded_resume_returns_due_timers_and_does_not_fire_them() {
        let (handle, cancel, mut notif_rx, _subagent_rx) = make_test_actor_with_subagents();
        set_paused(&handle, true, false).await;
        let due = create_task_due_in(&handle, "fold me", true, Duration::from_secs(1)).await;
        let later = create_task_due_in(&handle, "not yet", true, Duration::from_secs(600)).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let folded = set_paused(&handle, false, true).await;
        assert_eq!(folded.len(), 1, "{folded:?}");
        assert_eq!(folded[0].task_id, due);
        assert_eq!(folded[0].prompt, "fold me");
        assert_ne!(folded[0].task_id, later);
        assert!(
            !fired_within(&mut notif_rx, Duration::from_secs(2)).await,
            "a folded fire ran anyway"
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn descendant_still_running_skips_fire() {
        let (handle, cancel, _notif_rx, mut subagent_rx, resources) =
            make_test_actor_with_subagents_at(0);
        create_due_task(&handle, "watch ci", false).await;
        resources
            .lock()
            .await
            .get_or_default::<State<SchedulerState>>()
            .tasks[0]
            .last_fired_at = Some(Utc::now() - chrono::Duration::seconds(1));

        let first = next_subagent_spawn(&mut subagent_rx).await;
        let first_id = first.id.clone();
        answer_subagent_query(
            &mut subagent_rx,
            &first_id,
            SubagentSnapshotStatus::Completed {
                output: "ci checked".into(),
                tool_calls: 1,
                turns: 1,
                worktree_path: None,
            },
        )
        .await;
        answer_loop_unit_active(&mut subagent_rx, true).await;
        let next = tokio::time::timeout(Duration::from_millis(300), subagent_rx.recv()).await;
        assert!(!matches!(next, Ok(Some(SubagentEvent::Spawn(_)))));
        cancel.cancel();
    }

    #[tokio::test]
    async fn durable_delete_retries_persistence_and_reuses_version() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("missing");
        let persistence = Arc::new(crate::persistence::ResourcesPersistence::new_at(
            parent.join("resources_state.json"),
        ));
        let mut task = ScheduledTask::new(300, "retry".into(), true, true);
        task.id = "retry".into();
        let (handle, cancel, mut notifications, resources) =
            make_durable_actor(vec![task], persistence);
        let _ = next_acknowledged(&mut notifications).await;
        let error = delete(&handle, "retry").await.unwrap_err();
        assert_eq!(
            scheduler_tool_error(error).details.unwrap()["code"],
            "scheduler_persistence"
        );
        let (reply, response) = tokio::sync::oneshot::channel();
        handle
            .0
            .send(SchedulerCommand::Create {
                task: ScheduledTask::new(600, "unrelated".into(), true, true),
                reply,
            })
            .unwrap();
        assert!(matches!(
            response.await.unwrap(),
            Err(SchedulerError::RemovalPending(_))
        ));
        resources
            .lock()
            .await
            .get_or_default::<State<WebCitationCounter>>()
            .counter = 7;
        std::fs::create_dir(&parent).unwrap();
        let pending = tokio::spawn({
            let handle = handle.clone();
            async move { delete(&handle, "retry").await }
        });
        let delivery = next_acknowledged(&mut notifications).await;
        let removed = notification!(delivery.notification, ScheduledTaskRemoved);
        assert_eq!(removed.revision, 1);
        delivery.acknowledgement.unwrap().send(Ok(())).unwrap();
        assert!(pending.await.unwrap().unwrap());
        let persisted: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(parent.join("resources_state.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(persisted["state"]["fuigo_build.WebCitation"]["counter"], 7);
        assert_eq!(
            persisted["state"]["fuigo_build.Scheduler"]["tasks"],
            serde_json::json!([])
        );
        cancel.cancel();
    }

    #[tokio::test]
    async fn nondurable_explicit_delete_retries_same_tombstone() {
        let mut task = ScheduledTask::new(300, "retry ack".into(), true, false);
        task.id = "retry-ack".into();
        let (handle, cancel, mut notifications, _) = make_durable_actor(
            vec![task],
            Arc::new(crate::persistence::ResourcesPersistence::noop()),
        );
        let _ = next_acknowledged(&mut notifications).await;
        let first = tokio::spawn({
            let handle = handle.clone();
            async move { delete(&handle, "retry-ack").await }
        });
        let delivery = next_acknowledged(&mut notifications).await;
        let first_removed = notification!(delivery.notification, ScheduledTaskRemoved);
        delivery
            .acknowledgement
            .unwrap()
            .send(Err("updates unavailable".into()))
            .unwrap();
        assert_eq!(
            scheduler_tool_error(first.await.unwrap().unwrap_err())
                .details
                .unwrap()["code"],
            "scheduler_notification"
        );
        let retry = tokio::spawn({
            let handle = handle.clone();
            async move { delete(&handle, "retry-ack").await }
        });
        let delivery = next_acknowledged(&mut notifications).await;
        assert_eq!(
            notification!(delivery.notification, ScheduledTaskRemoved),
            first_removed
        );
        delivery.acknowledgement.unwrap().send(Ok(())).unwrap();
        assert!(retry.await.unwrap().unwrap());
        assert!(!delete(&handle, "retry-ack").await.unwrap());
        cancel.cancel();
    }

    #[tokio::test]
    async fn pending_delete_abandons_closed_durable_target_and_unblocks_mutations() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("missing");
        let mut task = ScheduledTask::new(300, "stuck".into(), true, true);
        task.id = "stuck".into();
        let (mut actor, _) = make_boundary_actor(vec![task], 0);
        actor.resources_persistence = Arc::new(crate::persistence::ResourcesPersistence::new_at(
            parent.join("resources_state.json"),
        ));
        let (plain, mut notifications) = ToolNotificationHandle::channel();
        let (durable, durable_rx) = ToolNotificationHandle::acknowledged_channel();
        actor.notification_handle = ToolNotificationHandle::tee(vec![plain, durable]);
        let version = actor.clock.snapshot();

        let (reply, response) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Delete {
                id: "stuck".into(),
                reply,
            })
            .await;
        assert!(matches!(
            response.await.unwrap(),
            Err(SchedulerError::Persistence(_))
        ));
        assert!(actor.pending_removal.is_some());
        assert!(notifications.try_recv().is_err());

        drop(durable_rx);
        let (reply, response) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Delete {
                id: "stuck".into(),
                reply,
            })
            .await;
        assert!(matches!(
            response.await.unwrap(),
            Err(SchedulerError::NoDurableNotificationConsumer)
        ));
        assert!(actor.pending_removal.is_none());
        assert_eq!(actor.clock.snapshot(), version);
        assert!(notifications.try_recv().is_err());

        let (reply, response) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Delete {
                id: "stuck".into(),
                reply,
            })
            .await;
        assert!(!response.await.unwrap().unwrap());

        let mut replacement = ScheduledTask::new(300, "replacement".into(), true, true);
        replacement.id = "replacement".into();
        let (reply, response) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Create {
                task: replacement,
                reply,
            })
            .await;
        response.await.unwrap().unwrap();
        let created = notification!(notifications.recv().await.unwrap(), ScheduledTaskCreated);
        assert_eq!(created.revision, 1);

        let (reply, response) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Update {
                id: "replacement".into(),
                prompt: Some("updated".into()),
                trigger: None,
                reply,
            })
            .await;
        response.await.unwrap().unwrap();
        let updated = notification!(notifications.recv().await.unwrap(), ScheduledTaskCreated);
        assert_eq!(updated.revision, 2);
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn explicit_delete_without_live_durable_target_has_no_side_effects() {
        let mut task = ScheduledTask::new(300, "no target".into(), true, false);
        task.id = "no-target".into();
        let (mut actor, _) = make_boundary_actor(vec![task], 0);
        let version = actor.clock.snapshot();
        let (plain, mut notifications) = ToolNotificationHandle::channel();
        let (closed, closed_rx) = ToolNotificationHandle::acknowledged_channel();
        drop(closed_rx);
        actor.notification_handle = ToolNotificationHandle::tee(vec![plain, closed]);
        let (reply, response) = tokio::sync::oneshot::channel();
        actor
            .handle_command(SchedulerCommand::Delete {
                id: "no-target".into(),
                reply,
            })
            .await;
        assert!(matches!(
            response.await.unwrap(),
            Err(SchedulerError::NoDurableNotificationConsumer)
        ));
        assert!(notifications.try_recv().is_err());
        assert_eq!(actor.clock.snapshot(), version);
        assert!(actor.pending_removal.is_none());
        assert_eq!(
            actor
                .resources
                .lock()
                .await
                .get::<State<SchedulerState>>()
                .unwrap()
                .tasks
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn pending_ack_cancellation_returns_before_actor_stops() {
        let mut task = ScheduledTask::new(300, "cancel".into(), true, true);
        task.id = "cancel".into();
        let (handle, cancel, mut notifications, resources) = make_durable_actor(
            vec![task],
            Arc::new(crate::persistence::ResourcesPersistence::noop()),
        );
        let _ = next_acknowledged(&mut notifications).await;
        let deletion = tokio::spawn({
            let handle = handle.clone();
            async move { delete(&handle, "cancel").await }
        });
        let delivery = next_acknowledged(&mut notifications).await;
        let _acknowledgement = delivery.acknowledgement;
        cancel.cancel();
        let result = tokio::time::timeout(MUST_ARRIVE, deletion)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, Err(SchedulerError::Cancelled)));
        tokio::time::timeout(MUST_ARRIVE, handle.0.closed())
            .await
            .unwrap();
        assert!(
            resources
                .lock()
                .await
                .get::<State<SchedulerState>>()
                .unwrap()
                .tasks
                .is_empty()
        );
    }

    #[tokio::test]
    async fn durable_expiry_persists_before_ack_and_commits_version() {
        let (persistence, mut saves) = crate::persistence::ResourcesPersistence::controlled();
        // A persisted scheduler needs a live scope to fire or expire (`is_dead`).
        let _scope = SchedulerScope::register(std::path::Path::new("/dev/null"));
        let mut actor = make_boundary_actor(vec![expired_task("expired", true)], 0).0;
        actor.resources_persistence = Arc::new(persistence);
        let (notification_handle, mut notifications) =
            ToolNotificationHandle::acknowledged_channel();
        actor.notification_handle = notification_handle;

        {
            let expiry = actor.fire_next_task();
            tokio::pin!(expiry);
            let (snapshot, persisted) = tokio::select! {
                _ = expiry.as_mut() => panic!("expiry must wait for resource persistence"),
                save = next_event(&mut saves) => save,
            };
            assert_eq!(
                snapshot["state"]["fuigo_build.Scheduler"]["tasks"],
                serde_json::json!([])
            );
            assert!(notifications.try_recv().is_err());
            persisted.send(Ok(())).unwrap();
            let delivery = tokio::select! {
                _ = expiry.as_mut() => panic!("expiry must wait for tombstone acknowledgement"),
                delivery = next_acknowledged(&mut notifications) => delivery,
            };
            let removed = notification!(delivery.notification, ScheduledTaskRemoved);
            assert_eq!(removed.revision, 1);
            delivery.acknowledgement.unwrap().send(Ok(())).unwrap();
            tokio::time::timeout(MUST_ARRIVE, expiry.as_mut())
                .await
                .unwrap();
        }
        assert_eq!(actor.clock.snapshot().revision(), 1);
        assert!(
            actor
                .resources
                .lock()
                .await
                .get::<State<SchedulerState>>()
                .unwrap()
                .tasks
                .is_empty()
        );
    }

    #[tokio::test]
    async fn expiry_persistence_failure_restores_and_blocks_while_plain_task_fires() {
        let (persistence, mut saves) = crate::persistence::ResourcesPersistence::controlled();
        // A persisted scheduler needs a live scope to fire or expire (`is_dead`).
        let _scope = SchedulerScope::register(std::path::Path::new("/dev/null"));
        let tasks = vec![expired_task("expired", true), due_one_shot("plain")];
        let (mut actor, mut notifications) = make_boundary_actor(tasks, 0);
        actor.resources_persistence = Arc::new(persistence);

        {
            let expiry = actor.fire_next_task();
            tokio::pin!(expiry);
            let (_, persisted) = tokio::select! {
                _ = expiry.as_mut() => panic!("expiry must wait for resource persistence"),
                save = next_event(&mut saves) => save,
            };
            persisted
                .send(Err(std::io::Error::other("disk unavailable")))
                .unwrap();
            tokio::time::timeout(MUST_ARRIVE, expiry.as_mut())
                .await
                .unwrap();
        }
        assert!(actor.blocked_expiries.contains("expired"));
        assert_eq!(actor.clock.snapshot().revision(), 0);
        assert!(notifications.try_recv().is_err());

        actor.fire_next_task().await;
        assert_eq!(
            (
                notification!(notifications.try_recv().unwrap(), ScheduledTaskFired).task_id,
                notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved).task_id,
            ),
            ("plain".to_string(), "plain".to_string())
        );
        actor.fire_next_task().await;
        assert!(saves.try_recv().is_err());
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn expiry_without_durable_target_blocks_only_expiry() {
        let tasks = vec![expired_task("expired", true), due_one_shot("plain")];
        let (mut actor, _) = make_boundary_actor(tasks, 0);
        let (notification_handle, mut notifications) = ToolNotificationHandle::channel();
        actor.notification_handle = notification_handle;

        actor.fire_next_task().await;
        assert!(actor.blocked_expiries.contains("expired"));
        assert!(notifications.try_recv().is_err());
        actor.fire_next_task().await;
        assert_eq!(
            (
                notification!(notifications.try_recv().unwrap(), ScheduledTaskFired).task_id,
                notification!(notifications.try_recv().unwrap(), ScheduledTaskRemoved).task_id,
            ),
            ("plain".to_string(), "plain".to_string())
        );
        actor.fire_next_task().await;
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn expiry_ack_failure_leaves_absent_and_continues_without_version_commit() {
        let tasks = vec![expired_task("expired", true), due_one_shot("plain")];
        let mut actor = make_boundary_actor(tasks, 0).0;
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("resources_state.json");
        // A persisted scheduler needs a live scope to fire or expire (`is_dead`).
        let _scope = SchedulerScope::register(&state_path);
        actor.resources_persistence = Arc::new(crate::persistence::ResourcesPersistence::new_at(
            state_path.clone(),
        ));
        let (notification_handle, mut notifications) =
            ToolNotificationHandle::acknowledged_channel();
        actor.notification_handle = notification_handle;

        let removed_revision = {
            let expiry = actor.fire_next_task();
            tokio::pin!(expiry);
            let delivery = tokio::select! {
                _ = expiry.as_mut() => panic!("expiry must wait for tombstone acknowledgement"),
                delivery = next_acknowledged(&mut notifications) => delivery,
            };
            let removed = notification!(delivery.notification, ScheduledTaskRemoved);
            let removed_revision = removed.revision;
            delivery
                .acknowledgement
                .unwrap()
                .send(Err("append failed".into()))
                .unwrap();
            tokio::time::timeout(MUST_ARRIVE, expiry.as_mut())
                .await
                .unwrap();
            removed_revision
        };
        assert_eq!(actor.clock.snapshot().revision(), 0);
        assert!(
            actor
                .resources
                .lock()
                .await
                .get::<State<SchedulerState>>()
                .unwrap()
                .tasks
                .iter()
                .all(|task| task.id != "expired")
        );
        let persisted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state_path).unwrap()).unwrap();
        assert!(
            persisted["state"]["fuigo_build.Scheduler"]["tasks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|task| task["id"] != "expired")
        );

        actor.fire_next_task().await;
        assert_eq!(
            notification!(
                next_acknowledged(&mut notifications).await.notification,
                ScheduledTaskFired
            )
            .task_id,
            "plain"
        );
        let plain_removed = next_acknowledged(&mut notifications).await;
        assert!(plain_removed.acknowledgement.is_none());
        assert_eq!(
            notification!(plain_removed.notification, ScheduledTaskRemoved).revision,
            removed_revision + 1
        );
        actor.fire_next_task().await;
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn expiry_persistence_cancellation_leaves_absent_and_stops_actor() {
        let (persistence, mut saves) = crate::persistence::ResourcesPersistence::controlled();
        // A persisted scheduler needs a live scope to fire or expire (`is_dead`).
        let _scope = SchedulerScope::register(std::path::Path::new("/dev/null"));
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.get_or_default::<State<SchedulerState>>().tasks =
            vec![expired_task("expired", true)];
        let shared = Arc::new(Mutex::new(resources));
        let (notification_handle, mut notifications) =
            ToolNotificationHandle::acknowledged_channel();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();
        let actor = SchedulerActor {
            resources: shared.clone(),
            resources_persistence: Arc::new(persistence),
            notification_handle,
            cmd_rx,
            cancel_token: cancel_token.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };
        let actor_task = tokio::spawn(actor.run());
        let (_, _withheld) = next_event(&mut saves).await;
        let announced = next_acknowledged(&mut notifications).await;
        assert!(announced.acknowledgement.is_none());
        assert!(matches!(
            announced.notification,
            ToolNotification::ScheduledTaskCreated(_)
        ));
        assert!(!actor_task.is_finished());
        cancel_token.cancel();
        tokio::time::timeout(MUST_ARRIVE, actor_task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            shared
                .lock()
                .await
                .get::<State<SchedulerState>>()
                .unwrap()
                .tasks
                .is_empty()
        );
        assert!(notifications.try_recv().is_err());
    }

    #[tokio::test]
    async fn cancel_with_no_tasks_sends_no_removed() {
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();

        let shared = Arc::new(Mutex::new(resources));
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (_cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let cancel_token = CancellationToken::new();

        let actor = SchedulerActor {
            resources: shared,
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::noop()),
            notification_handle: notif_handle,
            cmd_rx,
            cancel_token: cancel_token.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };

        let handle = tokio::spawn(actor.run());
        cancel_token.cancel();
        handle.await.expect("actor should complete");

        assert!(
            notif_rx.try_recv().is_err(),
            "no notifications expected when state is empty"
        );
    }

    /// Runs `shutdown` once, synchronously, at the point whose log message is `message` (`AT_FIRING`): a test hook for a
    /// window with no await in it (a shutdown on another thread can land there; a test can only land there this way).
    struct ShutdownOnEvent {
        message: &'static str,
        shutdown: parking_lot::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    /// Clears the hook on drop (a fire that never reached it).
    struct AtFiringGuard;

    impl Drop for AtFiringGuard {
        fn drop(&mut self) {
            AT_FIRING.with(|hook| hook.borrow_mut().take());
        }
    }

    impl ShutdownOnEvent {
        fn at_firing(self) -> AtFiringGuard {
            assert_eq!(
                self.message, "Firing scheduled task",
                "the only seam is the firing point"
            );
            let shutdown = self.shutdown.into_inner().expect("a hook");
            AT_FIRING.with(|hook| *hook.borrow_mut() = Some(shutdown));
            AtFiringGuard
        }
    }

    /// R5-H1: shutdown (cancel, last scope dropped, coordinator closed) while a background loop fire waits for
    /// resources after the coordinator answered "not active". The fire commits at `admit_fire` or not at all: no
    /// admission, no fire notification, no spawn.
    #[tokio::test]
    async fn shutdown_during_the_later_resources_wait_commits_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");
        let scope = SchedulerScope::register(&path);
        let mut task = ScheduledTask::new(60, "r5 loop".into(), true, false);
        task.foreground = false;
        task.created_at = Utc::now() - chrono::Duration::seconds(61);
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.get_or_default::<State<SchedulerState>>().tasks = vec![task];
        resources.insert(SubagentEventSender(events_tx));
        resources.insert(SessionIdResource("parent".to_owned()));
        let shared = Arc::new(Mutex::new(resources));
        let cancel = CancellationToken::new();
        let mut actor = SchedulerActor {
            resources: shared.clone(),
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::new_at(
                path.clone(),
            )),
            notification_handle: notif_handle,
            cmd_rx: mpsc::unbounded_channel().1,
            cancel_token: cancel.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: Some(scope.loop_spawns()),
        };
        let fire = tokio::spawn(async move { actor.fire_next_task().await });

        // Hold resources while answering the activity query, so the fire blocks at its later acquisition.
        let SubagentEvent::LoopUnitActive(query) = next_event(&mut events_rx).await else {
            panic!("expected the loop unit-active query");
        };
        let held = shared.lock().await;
        query
            .respond_to
            .send(LoopUnitState::Idle { last_ended: None })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !fire.is_finished(),
            "the fire must be blocked at the later resources wait"
        );

        cancel.cancel();
        drop(scope);
        events_rx.close();
        drop(held);
        tokio::time::timeout(MUST_ARRIVE, fire)
            .await
            .expect("the released fire finishes")
            .expect("join");

        let admitted = FIRE_ADMISSIONS.lock().contains_key(&path);
        assert!(
            !admitted,
            "a fire admitted after shutdown recreated FIRE_ADMISSIONS"
        );
        let mut spawns = 0;
        while let Ok(event) = events_rx.try_recv() {
            spawns += usize::from(matches!(event, SubagentEvent::Spawn(_)));
        }
        assert_eq!(spawns, 0, "a fire spawned after shutdown");
        // Grok R6 LOW 4: a cancelled resources wait publishes no upsert either.
        while let Ok(notification) = notif_rx.try_recv() {
            assert!(
                !matches!(
                    notification,
                    ToolNotification::ScheduledTaskFired(_)
                        | ToolNotification::ScheduledTaskCreated(_)
                ),
                "a fire or upsert was published after shutdown"
            );
        }
        let task = shared
            .lock()
            .await
            .get::<State<SchedulerState>>()
            .and_then(|state| state.tasks.first().cloned());
        assert!(
            task.is_some_and(|task| task.last_fired_at.is_some()),
            "the 1.0.38 cadence advance must stand"
        );
    }

    /// Grok R5 LOW 2: the foreground and one-shot arm has no await between the entry check and its commit, so the
    /// shutdown runs from a hook on the "Firing scheduled task" event inside that window. Nothing commits and nothing
    /// is published; the cadence advance and one-shot removal stand as in 1.0.38.
    #[tokio::test]
    async fn shutdown_before_a_foreground_or_one_shot_commit_commits_nothing() {
        for (recurring, foreground) in [(true, true), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("resources_state.json");
            let scope = SchedulerScope::register(&path);
            let cancel = CancellationToken::new();
            let mut task = ScheduledTask::new(60, "r5 foreground".into(), recurring, false);
            task.foreground = foreground;
            task.created_at = Utc::now() - chrono::Duration::seconds(61);
            let task_id = task.id.clone();
            let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
            let mut resources = Resources::new();
            resources.register_state::<SchedulerState>();
            resources.get_or_default::<State<SchedulerState>>().tasks = vec![task];
            let mut actor = SchedulerActor {
                resources: Arc::new(Mutex::new(resources)),
                resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::new_at(
                    path.clone(),
                )),
                notification_handle: notif_handle,
                cmd_rx: mpsc::unbounded_channel().1,
                cancel_token: cancel.clone(),
                clock: SchedulerClock::new(),
                pending_removal: None,
                blocked_expiries: HashSet::new(),
                loop_spawn_cancel: Some(scope.loop_spawns()),
            };
            let shut_down = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hook = ShutdownOnEvent::at_firing(ShutdownOnEvent {
                message: "Firing scheduled task",
                shutdown: parking_lot::Mutex::new(Some(Box::new({
                    let (cancel, shut_down) = (cancel.clone(), shut_down.clone());
                    move || {
                        cancel.cancel();
                        drop(scope);
                        shut_down.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }))),
            });
            actor.fire_next_task().await;
            drop(hook);

            assert!(
                shut_down.load(std::sync::atomic::Ordering::SeqCst),
                "the shutdown hook never ran"
            );
            let admitted = FIRE_ADMISSIONS.lock().contains_key(&path);
            assert!(
                !admitted,
                "recurring={recurring}: a fire admitted after shutdown recreated FIRE_ADMISSIONS"
            );
            while let Ok(notification) = notif_rx.try_recv() {
                assert!(
                    !matches!(
                        notification,
                        ToolNotification::ScheduledTaskFired(_)
                            | ToolNotification::ScheduledTaskCreated(_)
                            | ToolNotification::ScheduledTaskRemoved(_)
                    ),
                    "recurring={recurring}: a dead scheduler published"
                );
            }
            // 1.0.38 parity, no rollback: the recurring task keeps its cadence advance, the one-shot stays removed.
            let resources = actor.resources.lock().await;
            let task = resources
                .get::<State<SchedulerState>>()
                .and_then(|state| state.tasks.iter().find(|task| task.id == task_id).cloned());
            if recurring {
                assert!(
                    task.is_some_and(|task| task.last_fired_at.is_some()),
                    "a refused recurring fire must keep the 1.0.38 cadence advance"
                );
            } else {
                assert!(task.is_none(), "a refused one-shot was reinserted");
            }
        }
    }

    /// Astra R6-H2: a due one-shot is removed, a concurrent persistence snapshot captures the resources, then shutdown
    /// lands before the commit. What the snapshot persists and what the dying actor holds must agree with 1.0.38 (the
    /// one-shot gone from both), with no in-memory-only reinsert, and nothing is published.
    #[tokio::test]
    async fn refused_one_shot_matches_a_concurrent_snapshot_like_1_0_38() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");
        let scope = SchedulerScope::register(&path);
        let cancel = CancellationToken::new();
        let mut one_shot = ScheduledTask::new(60, "r6 one-shot".into(), false, false);
        one_shot.created_at = Utc::now() - chrono::Duration::seconds(61);
        let mut later = ScheduledTask::new(3600, "r6 later".into(), true, false);
        later.created_at = Utc::now();
        let later_id = later.id.clone();
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.get_or_default::<State<SchedulerState>>().tasks = vec![one_shot, later];
        let shared = Arc::new(Mutex::new(resources));
        let mut actor = SchedulerActor {
            resources: shared.clone(),
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::new_at(
                path.clone(),
            )),
            notification_handle: notif_handle,
            cmd_rx: mpsc::unbounded_channel().1,
            cancel_token: cancel.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: Some(scope.loop_spawns()),
        };
        let snapshot: Arc<parking_lot::Mutex<Option<Vec<String>>>> = Arc::default();
        let hook = ShutdownOnEvent::at_firing(ShutdownOnEvent {
            message: "Firing scheduled task",
            shutdown: parking_lot::Mutex::new(Some(Box::new({
                let (cancel, shared, snapshot) = (cancel.clone(), shared.clone(), snapshot.clone());
                move || {
                    // The concurrent persistence snapshot, taken after the removal and before the commit.
                    let res = shared
                        .try_lock()
                        .expect("the fire released resources before its commit");
                    *snapshot.lock() = res
                        .get::<State<SchedulerState>>()
                        .map(|state| state.tasks.iter().map(|task| task.id.clone()).collect());
                    drop(res);
                    cancel.cancel();
                    drop(scope);
                }
            }))),
        });
        actor.fire_next_task().await;
        drop(hook);

        let persisted = snapshot
            .lock()
            .clone()
            .expect("the snapshot hook never ran");
        assert_eq!(
            persisted,
            vec![later_id.clone()],
            "the snapshot holds what 1.0.38 persists"
        );
        let in_memory: Vec<String> = shared
            .lock()
            .await
            .get::<State<SchedulerState>>()
            .map(|state| state.tasks.iter().map(|task| task.id.clone()).collect())
            .unwrap_or_default();
        assert_eq!(
            in_memory, persisted,
            "the dying actor diverged from the persisted state (in-memory-only reinsert)"
        );
        assert!(!FIRE_ADMISSIONS.lock().contains_key(&path));
        while let Ok(notification) = notif_rx.try_recv() {
            assert!(
                !matches!(
                    notification,
                    ToolNotification::ScheduledTaskFired(_)
                        | ToolNotification::ScheduledTaskCreated(_)
                        | ToolNotification::ScheduledTaskRemoved(_)
                ),
                "a refused one-shot fire published"
            );
        }
    }

    /// Fable R6 MEDIUM / Grok R6 LOW 1: cancelled while the background fire waits on the coordinator's unit-active
    /// query. The cancel arm returns `Dead`: no spawn, no fire, no `ScheduledTaskCreated` upsert, no admission, and the
    /// cadence advance stands as in 1.0.38.
    #[tokio::test]
    async fn shutdown_during_the_unit_active_wait_publishes_no_upsert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");
        let scope = SchedulerScope::register(&path);
        let mut task = ScheduledTask::new(60, "r6 loop".into(), true, false);
        task.foreground = false;
        task.created_at = Utc::now() - chrono::Duration::seconds(61);
        let task_id = task.id.clone();
        let (notif_handle, mut notif_rx) = auto_acknowledged_notifications();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let mut resources = Resources::new();
        resources.register_state::<SchedulerState>();
        resources.get_or_default::<State<SchedulerState>>().tasks = vec![task];
        resources.insert(SubagentEventSender(events_tx));
        resources.insert(SessionIdResource("parent".to_owned()));
        let shared = Arc::new(Mutex::new(resources));
        let cancel = CancellationToken::new();
        let mut actor = SchedulerActor {
            resources: shared.clone(),
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::new_at(
                path.clone(),
            )),
            notification_handle: notif_handle,
            cmd_rx: mpsc::unbounded_channel().1,
            cancel_token: cancel.clone(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: Some(scope.loop_spawns()),
        };
        let fire = tokio::spawn(async move { actor.fire_next_task().await });

        // Leave the query unanswered (the reply sender stays alive) and shut down.
        let SubagentEvent::LoopUnitActive(_query) = next_event(&mut events_rx).await else {
            panic!("expected the loop unit-active query");
        };
        cancel.cancel();
        drop(scope);
        tokio::time::timeout(MUST_ARRIVE, fire)
            .await
            .expect("the cancelled fire finishes")
            .expect("join");

        assert!(!FIRE_ADMISSIONS.lock().contains_key(&path));
        let mut spawns = 0;
        while let Ok(event) = events_rx.try_recv() {
            spawns += usize::from(matches!(event, SubagentEvent::Spawn(_)));
        }
        assert_eq!(spawns, 0, "a cancelled fire spawned");
        while let Ok(notification) = notif_rx.try_recv() {
            assert!(
                !matches!(
                    notification,
                    ToolNotification::ScheduledTaskFired(_)
                        | ToolNotification::ScheduledTaskCreated(_)
                ),
                "a cancelled scheduler published"
            );
        }
        let last_fired_at = shared
            .lock()
            .await
            .get::<State<SchedulerState>>()
            .and_then(|state| state.tasks.iter().find(|task| task.id == task_id).cloned())
            .and_then(|task| task.last_fired_at);
        assert!(
            last_fired_at.is_some(),
            "the 1.0.38 cadence advance must stand"
        );
    }

    /// The commit is atomic with the last scope's drop: racing that drop on another thread against `admit_fire` never
    /// leaves an admission for a path with no live scope.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admit_fire_racing_the_last_scope_drop_never_outlives_the_scope() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("resources_state.json");
        let mut actor = SchedulerActor {
            resources: Arc::new(Mutex::new(Resources::new())),
            resources_persistence: Arc::new(crate::persistence::ResourcesPersistence::new_at(
                path.clone(),
            )),
            notification_handle: ToolNotificationHandle::channel().0,
            cmd_rx: mpsc::unbounded_channel().1,
            cancel_token: CancellationToken::new(),
            clock: SchedulerClock::new(),
            pending_removal: None,
            blocked_expiries: HashSet::new(),
            loop_spawn_cancel: None,
        };
        let base = Utc::now();
        for i in 0..2000 {
            let scope = SchedulerScope::register(&path);
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let dropper = std::thread::spawn({
                let barrier = barrier.clone();
                move || {
                    barrier.wait();
                    drop(scope);
                }
            });
            let admitter = std::thread::spawn({
                let barrier = barrier.clone();
                move || {
                    barrier.wait();
                    let _ = actor.admit_fire("race", base + chrono::Duration::seconds(i));
                    actor
                }
            });
            dropper.join().unwrap();
            actor = admitter.join().unwrap();
            let admitted = FIRE_ADMISSIONS.lock().contains_key(&path);
            let scoped = STATE_FILE_SCOPES.lock().contains_key(&path);
            assert!(
                !admitted || scoped,
                "iteration {i}: an admission outlived the last scope over its path"
            );
        }
    }
}
