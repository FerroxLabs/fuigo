use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SchedulerVersion {
    generation: uuid::Uuid,
    revision: u64,
}

impl SchedulerVersion {
    pub(super) fn generation(self) -> String {
        self.generation.to_string()
    }

    pub(super) fn revision(self) -> u64 {
        self.revision
    }

    pub(super) fn generation_id(self) -> uuid::Uuid {
        self.generation
    }

    #[cfg(test)]
    pub(super) fn from_parts(generation: uuid::Uuid, revision: u64) -> Self {
        Self {
            generation,
            revision,
        }
    }
}

#[derive(Debug)]
pub(crate) struct SchedulerClock {
    version: SchedulerVersion,
}

#[derive(Debug)]
pub(crate) struct SchedulerReservation {
    source: SchedulerVersion,
    generation: uuid::Uuid,
    next_revision: u64,
    remaining: u64,
    rollover: Option<GenerationRollover>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GenerationRollover {
    pub(crate) old_generation: uuid::Uuid,
    pub(crate) new_generation: uuid::Uuid,
}

pub(crate) struct SchedulerCommit {
    pub(crate) version: SchedulerVersion,
    pub(crate) rollover: Option<GenerationRollover>,
}

impl SchedulerReservation {
    pub(crate) fn version_at(&self, offset: u64) -> SchedulerVersion {
        assert!(
            offset < self.remaining,
            "scheduler reservation offset is exhausted"
        );
        SchedulerVersion {
            generation: self.generation,
            revision: self.next_revision + offset,
        }
    }

    pub(crate) fn commit_next(&mut self, clock: &mut SchedulerClock) -> SchedulerCommit {
        assert!(self.remaining > 0, "scheduler reservation is exhausted");
        let rollover = self.rollover;
        let expected_source = rollover.map_or(
            SchedulerVersion {
                generation: self.generation,
                revision: self.next_revision - 1,
            },
            |_| self.source,
        );
        assert_eq!(
            clock.version, expected_source,
            "stale scheduler reservation"
        );

        let version = self.version_at(0);
        clock.version = version;
        self.rollover = None;
        self.remaining -= 1;
        if self.remaining > 0 {
            self.next_revision = self
                .next_revision
                .checked_add(1)
                .expect("preflighted revision");
        }
        SchedulerCommit { version, rollover }
    }
}

impl SchedulerClock {
    pub(crate) fn new() -> Self {
        Self {
            version: SchedulerVersion {
                generation: uuid::Uuid::now_v7(),
                revision: 0,
            },
        }
    }

    pub(crate) fn snapshot(&self) -> SchedulerVersion {
        self.version
    }

    pub(crate) fn prepare_transition(&self, count: usize) -> SchedulerReservation {
        assert!(
            count > 0 && count <= MAX_SCHEDULER_TRANSITIONS,
            "invalid scheduler reservation size"
        );
        let count = count as u64;
        let rollover =
            self.version
                .revision
                .checked_add(count)
                .is_none()
                .then(|| GenerationRollover {
                    old_generation: self.version.generation,
                    new_generation: uuid::Uuid::now_v7(),
                });
        SchedulerReservation {
            source: self.version,
            generation: rollover
                .map(|rollover| rollover.new_generation)
                .unwrap_or(self.version.generation),
            next_revision: if rollover.is_some() {
                1
            } else {
                self.version.revision + 1
            },
            remaining: count,
            rollover,
        }
    }

    #[cfg(test)]
    pub(super) fn at_revision_for_test(revision: u64) -> Self {
        let mut clock = Self::new();
        clock.version.revision = revision;
        clock
    }
}

impl Default for SchedulerClock {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(thiserror::Error, Debug)]
pub enum SchedulerError {
    #[error("invalid interval: {0}")]
    InvalidInterval(String),

    #[error("maximum of {0} scheduled tasks reached")]
    TaskLimitReached(usize),

    #[error("no scheduled task with id {0}; call scheduler_list to see active task ids")]
    TaskNotFound(String),

    #[error("failed to persist scheduler resources: {0}")]
    Persistence(#[source] std::io::Error),

    #[error("failed to publish scheduler tombstone: {0}")]
    Notification(#[source] crate::notification::NotificationAcknowledgementError),

    #[error("durable scheduler removal requires an acknowledging notification consumer")]
    NoDurableNotificationConsumer,

    #[error("scheduler removal for {0} is pending")]
    RemovalPending(String),

    #[error("scheduler removal cancelled")]
    Cancelled,

    #[error("scheduler removal timed out")]
    Timeout,
}

pub fn scheduler_tool_error(error: SchedulerError) -> fuigo_tool_runtime::ToolError {
    let code = match &error {
        SchedulerError::InvalidInterval(_)
        | SchedulerError::TaskLimitReached(_)
        | SchedulerError::TaskNotFound(_) => "scheduler_invalid_request",
        SchedulerError::Persistence(_) => "scheduler_persistence",
        SchedulerError::Notification(_) => "scheduler_notification",
        SchedulerError::NoDurableNotificationConsumer => "scheduler_durability_unavailable",
        SchedulerError::RemovalPending(_) => "scheduler_removal_pending",
        SchedulerError::Cancelled => "scheduler_cancelled",
        SchedulerError::Timeout => "scheduler_timeout",
    };
    fuigo_tool_runtime::ToolError::custom(code, error.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledTask {
    pub id: String,
    pub interval_secs: u64,
    pub prompt: String,
    #[serde(default = "default_recurring")]
    pub recurring: bool,
    #[serde(default)]
    pub durable: bool,
    #[serde(default)]
    pub foreground: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub on_files: Vec<String>,
    #[serde(default)]
    pub paused: bool,
    pub created_at: DateTime<Utc>,
    pub last_fired_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_subagent_id: Option<String>,
    #[serde(default)]
    pub iterations_since_fresh: u32,
    /// Set when the prompt is patched: the next fire starts a fresh
    /// transcript instead of resuming the old task's. The anchor itself is
    /// kept until then so the in-flight guard can still see a running
    /// iteration.
    #[serde(default)]
    pub chain_reset_pending: bool,
}

pub const LOOP_FRESH_CHAIN_EVERY: u32 = 10;

pub const LOOP_COMPLETION_OUTPUT_CAP: usize = 4_000;

/// How long a recurring scheduled task lives before auto-expiry. Single source of truth for the
/// TTL: task construction stamps `expires_at = now + days(this)`, and user-facing copy (pager
/// notice, tool descriptions) must read the same constant so the number cannot drift.
pub use fuigo_tools_api::slash_commands::RECURRING_TASK_TTL_DAYS;

const MAX_SCHEDULER_TRANSITIONS: usize = 50;

fn default_recurring() -> bool {
    true
}

impl ScheduledTask {
    pub fn new(interval_secs: u64, prompt: String, recurring: bool, durable: bool) -> Self {
        Self::with_fire_immediately(interval_secs, prompt, recurring, durable, false)
    }

    pub fn with_fire_immediately(
        interval_secs: u64,
        prompt: String,
        recurring: bool,
        durable: bool,
        fire_immediately: bool,
    ) -> Self {
        let now = Utc::now();
        // When fire_immediately is true, anchor created_at in the past so that
        // next_fire_at() = created_at + interval = now, firing on the first tick.
        let created_at = if fire_immediately {
            now - chrono::Duration::seconds(interval_secs as i64)
        } else {
            now
        };
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            interval_secs,
            prompt,
            recurring,
            durable,
            foreground: false,
            cron: None,
            on_files: Vec::new(),
            paused: false,
            created_at,
            last_fired_at: None,
            expires_at: if recurring {
                Some(now + chrono::Duration::days(RECURRING_TASK_TTL_DAYS))
            } else {
                None
            },
            last_subagent_id: None,
            iterations_since_fresh: 0,
            chain_reset_pending: false,
        }
    }

    pub fn human_schedule(&self) -> String {
        if let Some(cron) = &self.cron {
            format!("cron {cron}")
        } else if !self.on_files.is_empty() {
            "on file changes".to_owned()
        } else {
            super::interval::interval_to_human(self.interval_secs)
        }
    }

    /// Next automatic fire from the cadence anchor; file triggers have no calendar time.
    pub fn next_fire_at(&self) -> Option<DateTime<Utc>> {
        if self.paused || !self.on_files.is_empty() {
            return None;
        }
        self.fire_after(self.last_fired_at.unwrap_or(self.created_at))
    }

    pub(super) fn fire_after(&self, anchor: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if let Some(cron) = &self.cron {
            super::cron::Cron::parse(cron)?.next_after(anchor, &chrono::Local)
        } else {
            Some(anchor + chrono::Duration::seconds(self.interval_secs as i64))
        }
    }

    /// Wake for expiry even if the task is paused, file-triggered, or has a later fire.
    pub fn next_wake_at(&self) -> Option<DateTime<Utc>> {
        self.next_fire_at().into_iter().chain(self.expires_at).min()
    }

    /// Whether this task has expired (recurring tasks only).
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|exp| now >= exp)
    }

    /// The next run still to come; `None` for an expired task or a one-shot that already ran.
    pub fn pending_fire_at(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        if self.is_expired(now) || (!self.recurring && self.last_fired_at.is_some()) {
            return None;
        }
        self.next_fire_at()
    }
}

/// Persisted state for the scheduler, stored via Resources + ResourcesPersistence.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchedulerState {
    #[serde(default)]
    pub tasks: Vec<ScheduledTask>,
    #[serde(
        default,
        rename = "occurrenceJournal",
        skip_serializing_if = "super::occurrence_journal::OccurrenceJournal::is_empty"
    )]
    pub(crate) occurrence_journal: super::occurrence_journal::OccurrenceJournal,
}

crate::register_resource!("fuigo_build", "Scheduler", SchedulerState);

#[derive(Debug, Clone)]
pub struct SchedulerSnapshot {
    // Consumed by the authoritative scheduler snapshot layer in the next migration PR.
    #[allow(dead_code)]
    pub(crate) version: SchedulerVersion,
    pub tasks: Vec<ScheduledTask>,
}

/// Handle for tools to communicate with the SchedulerActor.
/// Ephemeral -- not serialized, not persisted. Inserted via `resources.insert()`.
#[derive(Clone)]
pub struct SchedulerHandle(pub mpsc::UnboundedSender<SchedulerCommand>);

/// Live trust lookup supplied by the session, so reconfiguring trust applies to the next event.
pub struct SchedulerFolderTrust(pub fn(&std::path::Path) -> bool);

/// The session's Git repository includes local excludes alongside .gitignore.
pub struct SchedulerGitIgnored(pub fn(&std::path::Path, &[std::path::PathBuf]) -> bool);

pub enum ScheduleTrigger {
    Interval(u64),
    Cron(String),
    Files(Vec<String>),
}

impl ScheduleTrigger {
    pub fn apply(self, task: &mut ScheduledTask) {
        task.cron = None;
        task.on_files.clear();
        match self {
            Self::Interval(secs) => task.interval_secs = secs,
            Self::Cron(expr) => {
                task.interval_secs = (RECURRING_TASK_TTL_DAYS as u64 + 1) * 86_400;
                task.cron = Some(expr);
            }
            Self::Files(patterns) => {
                task.interval_secs = (RECURRING_TASK_TTL_DAYS as u64 + 1) * 86_400;
                task.on_files = patterns;
            }
        }
    }
}

pub enum SchedulerCommand {
    Create {
        task: ScheduledTask,
        reply: oneshot::Sender<Result<(ScheduledTask, Vec<String>), SchedulerError>>,
    },
    Update {
        id: String,
        prompt: Option<String>,
        trigger: Option<ScheduleTrigger>,
        reply: oneshot::Sender<Result<(ScheduledTask, Vec<String>), SchedulerError>>,
    },
    SetTaskPaused {
        id: String,
        paused: bool,
        reply: oneshot::Sender<Result<(), SchedulerError>>,
    },
    RunNow {
        id: String,
        reply: oneshot::Sender<Result<(), SchedulerError>>,
    },
    Event {
        paths: Vec<std::path::PathBuf>,
        /// When the file watcher saw the change, not when the scheduler gets to it: a busy scheduler must not make
        /// a run's own last write look later than it was.
        seen: DateTime<Utc>,
    },
    /// The turn that ran a foreground file fire of this task ended: the task sees changes again.
    FileRunEnded { task_id: String },
    Delete {
        id: String,
        reply: oneshot::Sender<Result<bool, SchedulerError>>,
    },
    List {
        reply: oneshot::Sender<SchedulerSnapshot>,
    },
    /// P189 (session park): while paused, nothing fires; a task that comes due waits. Resuming with
    /// `fold_overdue` folds every task that came due (a recurring one advances to its next interval, a
    /// one-shot, durable or not, is removed) and returns them, so the caller can tell the next turn instead
    /// of running them; resuming without it lets them fire as usual.
    ///
    /// With `fold`, the fold is a transaction: the reply (carrying the transaction's id) lists the due tasks
    /// WITHOUT changing anything, and the actor (still paused) waits up to [`FOLD_COMMIT_WAIT`] for the commit.
    /// Only a commit carrying the SAME id folds them; if the reply could not be delivered (the caller timed
    /// out), nothing is waited for and nothing is folded. Otherwise nothing is mutated and the tasks fire as
    /// usual after the resume, so a fire is never advanced without its reminder being delivered.
    ///
    /// `op` is the park operation issuing the command. The pause is OWNED by the op that set it: a resume from
    /// another op (a withdrawn park resuming after its replacement paused again) changes nothing and folds
    /// nothing.
    SetPaused {
        op: u64,
        paused: bool,
        fold_overdue: bool,
        reply: oneshot::Sender<FoldReply>,
        fold: Option<FoldTxn>,
    },
}

/// Identity of one fold transaction: the park op plus a caller nonce, so a stale commit never folds a later one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FoldId {
    pub op: u64,
    pub nonce: u64,
}

/// The receiving half of a fold transaction (see [`SchedulerCommand::SetPaused`]).
#[derive(Debug)]
pub struct FoldTxn {
    pub id: FoldId,
    pub commit: oneshot::Receiver<FoldId>,
}

/// The reply to `SetPaused`: the due tasks, and the id of the fold transaction they were listed for (`None`
/// when the command was not a transactional fold).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FoldReply {
    pub id: Option<FoldId>,
    pub fires: Vec<FoldedFire>,
}

/// How long a two-phase fold waits for its commit (see [`SchedulerCommand::SetPaused`]).
pub const FOLD_COMMIT_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// A scheduled fire that came due while the session was parked and was folded into the next turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldedFire {
    pub task_id: String,
    pub prompt: String,
    pub human_schedule: String,
}

/// Actor-private pause state (P189): the park op that owns the pause, if any. Kept in the scheduler's resources.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SchedulerPaused(pub(crate) Option<u64>);

/// Actor-private file-trigger state, kept in the scheduler's resources and never persisted: the changes that arrived
/// inside a task's minute since its last fire, fired once when that minute closes, and the file fires still queued
/// or running, during which the task's changes are its own and ignored.
#[derive(Debug, Default)]
pub(crate) struct FileFires {
    pub(crate) trailing: std::collections::HashMap<String, Vec<String>>,
    pub(crate) runs: std::collections::HashMap<String, FileRun>,
    /// Changes made inside a run's end grace: they never fire by themselves, and ride along with the task's next fire.
    pub(crate) tail: std::collections::HashMap<String, Vec<String>>,
    /// Background file tasks this scheduler fired or asked the coordinator about. A task that fired before this
    /// scheduler existed (the toolset was rebuilt) may still have a child running whose run this scheduler never
    /// recorded: its first change asks the coordinator.
    pub(crate) known: std::collections::HashSet<String>,
}

/// Actor-private, never persisted: the timed tasks whose skip in a folder that is not trusted was already announced.
/// Cleared once a timed fire runs in a trusted folder, so a later untrust is announced again. A one-off in it is held
/// pending (not selected for a timed fire) until then.
#[derive(Debug, Default)]
pub(crate) struct UntrustedSkips(pub(crate) std::collections::HashSet<String>);

/// One file fire still queued or running.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FileRun {
    pub(crate) started: DateTime<Utc>,
    /// A background child, which the coordinator reports on; a foreground run reports its end with
    /// [`SchedulerCommand::FileRunEnded`].
    pub(crate) background: bool,
    pub(crate) ended: Option<DateTime<Utc>>,
    /// Until when the coordinator's lack of an answer stands: a background run counts as running and is not asked
    /// again for every change.
    pub(crate) unknown_until: Option<DateTime<Utc>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_recurring_tasks_expire_after_thirty_days() {
        let task = ScheduledTask::new(300, "check deploy".into(), true, false);
        assert_eq!(
            task.expires_at.unwrap() - task.created_at,
            chrono::Duration::days(30)
        );
    }

    #[test]
    fn new_recurring_task_has_ttl_expiry() {
        let task = ScheduledTask::new(300, "check deploy".into(), true, false);
        assert!(task.expires_at.is_some());
        let expiry = task.expires_at.unwrap();
        let diff = expiry - task.created_at;
        assert_eq!(diff.num_days(), RECURRING_TASK_TTL_DAYS);
    }

    #[test]
    fn new_one_shot_task_has_no_expiry() {
        let task = ScheduledTask::new(300, "check deploy".into(), false, false);
        assert!(task.expires_at.is_none());
    }

    #[test]
    fn cron_uses_calendar_time_instead_of_interval_and_pause_suppresses_it() {
        let mut task = ScheduledTask::new(300, "check".into(), true, false);
        task.created_at = "2026-04-04T12:03:15Z".parse().unwrap();
        task.cron = Some("*/10 * * * *".into());
        let next = task.next_fire_at().unwrap();
        assert_eq!(
            chrono::Timelike::minute(&next.with_timezone(&chrono::Local)) % 10,
            0
        );
        assert!(next > task.created_at);
        assert_ne!(next, task.created_at + chrono::Duration::minutes(5));
        task.paused = true;
        assert_eq!(task.next_fire_at(), None);
        assert_eq!(task.next_wake_at(), task.expires_at);
    }

    #[test]
    fn next_fire_at_uses_created_at_when_never_fired() {
        let task = ScheduledTask::new(300, "test".into(), true, false);
        let expected = task.created_at + chrono::Duration::seconds(300);
        assert_eq!(task.next_fire_at(), Some(expected));
    }

    #[test]
    fn next_fire_at_uses_last_fired_at_when_present() {
        let mut task = ScheduledTask::new(300, "test".into(), true, false);
        let fired = Utc::now();
        task.last_fired_at = Some(fired);
        let expected = fired + chrono::Duration::seconds(300);
        assert_eq!(task.next_fire_at(), Some(expected));
    }

    #[test]
    fn is_expired_returns_true_when_past_expiry() {
        let mut task = ScheduledTask::new(300, "test".into(), true, false);
        task.expires_at = Some(Utc::now() - chrono::Duration::hours(1));
        assert!(task.is_expired(Utc::now()));
    }

    #[test]
    fn is_expired_returns_false_when_before_expiry() {
        let task = ScheduledTask::new(300, "test".into(), true, false);
        assert!(!task.is_expired(Utc::now()));
    }

    #[test]
    fn is_expired_returns_false_for_one_shot() {
        let task = ScheduledTask::new(300, "test".into(), false, false);
        assert!(!task.is_expired(Utc::now()));
    }

    #[test]
    fn legacy_state_defaults_recurring_and_durable_fields() {
        let json = r#"{"id":"abc123","intervalSecs":300,"prompt":"check",
                       "createdAt":"2026-01-01T00:00:00Z",
                       "lastFiredAt":null,"expiresAt":null}"#;
        let task: ScheduledTask = serde_json::from_str(json).unwrap();
        assert!(task.recurring && !task.durable);
    }

    #[test]
    fn task_ids_are_full_unique_uuid_v7_values() {
        let first = ScheduledTask::new(300, "first".into(), true, false);
        let second = ScheduledTask::new(300, "second".into(), true, false);

        assert_ne!(first.id, second.id);
        for id in [&first.id, &second.id] {
            let parsed = uuid::Uuid::parse_str(id).unwrap();
            assert_eq!(parsed.get_version_num(), 7);
            assert_eq!(parsed.to_string(), *id);
        }
    }

    #[test]
    fn clocks_start_with_fresh_uuid_v7_generations() {
        let first = SchedulerClock::new().snapshot();
        let second = SchedulerClock::new().snapshot();

        assert_ne!(first.generation, second.generation);
        assert_eq!(first.generation.get_version_num(), 7);
        assert_eq!(first.revision(), 0);
    }

    #[test]
    fn reservation_preflights_and_commits_in_order() {
        let mut clock = SchedulerClock::new();
        let mut reservation = clock.prepare_transition(2);

        assert_eq!(clock.snapshot().revision(), 0);
        let first = reservation.commit_next(&mut clock);
        assert_eq!(first.version.revision(), 1);
        assert!(first.rollover.is_none());
        assert_eq!(reservation.commit_next(&mut clock).version.revision(), 2);
        assert_eq!(clock.snapshot().revision(), 2);

        let mut boundary = SchedulerClock::at_revision_for_test(u64::MAX - 1);
        let mut final_step = boundary.prepare_transition(1);
        assert_eq!(
            final_step.commit_next(&mut boundary).version.revision(),
            u64::MAX
        );
        let exhausted = SchedulerClock::at_revision_for_test(u64::MAX - 1);
        let old_generation = exhausted.snapshot().generation;
        let reservation = exhausted.prepare_transition(2);
        let rollover = reservation.rollover.unwrap();
        assert_eq!(rollover.old_generation, old_generation);
        assert_ne!(rollover.new_generation, old_generation);
        assert_eq!(exhausted.snapshot().revision(), u64::MAX - 1);
    }

    #[test]
    fn stale_rollover_commit_does_not_mutate_clock() {
        let mut clock = SchedulerClock::at_revision_for_test(u64::MAX);
        let mut stale = clock.prepare_transition(1);
        clock = SchedulerClock::new();
        let before = clock.snapshot();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = stale.commit_next(&mut clock);
        }));

        assert!(result.is_err());
        assert_eq!(clock.snapshot(), before);
    }
}
