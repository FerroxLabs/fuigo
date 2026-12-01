//! `Bash(rm …)` deny and ask rules against each `rm` operand respelled the ways that name the same file.
//!
//! Escalation only: every respelled form is matched against the deny and ask rules alone (never an allow rule, never
//! the allow-chain walk), so a respelling can add a deny or an ask and nothing else. Each form is built from what the
//! shell hands `rm`: decoded argv words as they are, and a word the parser kept as its source spelling (an expansion it
//! could not pin) expanded only where bash expands it (`~`, `~+`, `$HOME`, `$PWD`). The forms are linear in the operand
//! count; only the cross-operand spelling combinations, which are not, are bounded.
//!
//! The 1.0.50 forms are not built here: `rm_operand_forms` (1.0.50's own generator, unchanged) builds them and the
//! policy checks every one with its plain prefix test, never budgeted or dropped. A form built here is new exactly
//! when its text is not one of those (set membership, round-4 restructure); only new forms are checked here, and
//! they match only at a path boundary (round-3 HIGH-1): the rule's literal text must end at the end, at whitespace,
//! at a `/`, or itself end in `/`. An in-cwd operand's absolute spelling also passes a `/` or a wildcard only when the
//! path the rule names lies strictly inside the cwd or outside its ancestry, never `/`, the cwd, an ancestor of it,
//! the home directory or an ancestor of it, nor a string prefix of one ([`RmRule::below`], round-4 M2, M4). Only new
//! forms are bounded (option dedupe, byte and combination budgets), and the filesystem facts they need are read off
//! the caller's thread with the read-target timeout; past it no new form is checked (1.0.50 behaviour).

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use fuigo_paths::normalize_lexically;
use fuigo_tools::util::path_match::{RuleBase, path_match_string, resolve_following_symlinks};

use super::{
    CompiledPolicy, GateDecision, MatchContext, all_commands_from_script, deny_reason,
    glob_matches, normalize_command_words, normalized_command_head, rm_operand_spellings,
};
use crate::file_system::file_identity;
use crate::permission::types::{PermissionRule, RuleAction, ToolFilter};

/// Most cross-operand spelling combinations checked for one `rm` (item 8), and most bytes they may take together.
/// The per-operand forms and the rank forms (every operand respelled at once) are always checked in full.
const COMBO_CAP: usize = 64;
const COMBO_BYTES_CAP: usize = 256 * 1024;
/// Most bytes of distinct option words the per-operand forms carry; words past it still set `-r`/`-f`.
const OPTIONS_CAP: usize = 256;
/// Most operand count times verbatim option bytes for which the verbatim option text also leads each operand.
const WRITTEN_PREFIX_BUDGET: usize = 1 << 20;

/// One deny or ask rule that can match an `rm` form.
struct RmRule<'a> {
    rule: &'a PermissionRule,
    matcher: Option<&'a glob::Pattern>,
    /// The pattern before its first wildcard: a form that does not start with it cannot match.
    literal: &'a str,
    /// The pattern after its last wildcard: a form the glob matches ends with it.
    suffix: &'a str,
    /// The rule's literal directory, when an in-cwd operand may be matched by its absolute spelling (see [`rule_dir`]).
    dir: Option<RuleDir>,
    /// An in-cwd operand's absolute spelling may match past a `/` or through a wildcard (see [`names_a_scoped_path`]).
    below: bool,
}

/// Which match test a new form meets (see [`RmRule::matches`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    /// A path boundary.
    New,
    /// It holds an in-cwd operand's absolute spelling: a path boundary, and past it only below a scoped rule.
    InCwdAbsolute,
}

impl Form {
    fn of(in_cwd_absolute: bool) -> Self {
        if in_cwd_absolute {
            Self::InCwdAbsolute
        } else {
            Self::New
        }
    }
}

struct RuleDir {
    path: PathBuf,
    /// The rule spells the directory `~/…`.
    tilde: bool,
}

impl RmRule<'_> {
    /// The policy's Bash rule test (`pattern_matches`), behind the literal-prefix shortcut, at a path boundary: the
    /// pattern must end at the form's end, at whitespace, at a `/`, or itself end in `/` (round-4 L1). So
    /// `Bash(rm ~/secret)` does not reach `/home/u/secretary`. A form holding an in-cwd operand's absolute spelling
    /// passes the `/` or a wildcard only when [`Self::below`], so `Bash(rm -rf <cwd>)` reaches `rm -rf .` but not
    /// `rm -rf build`; every other form passes them (round-4 M2: `Bash(rm -rf ~)` reaches `rm -rf $HOME/x`,
    /// `Bash(rm *.pem)` an on-disk `key.pem`). The glob runs only once `afford` covers its estimated work, the form's
    /// length times the pattern's (round-9 H2: one match is not interruptible, and is quadratic at worst).
    fn matches(&self, form: &str, kind: Form, afford: &mut dyn FnMut(usize) -> bool) -> bool {
        let form = form.trim_start();
        if !form.starts_with(self.literal) {
            return false;
        }
        let deeper = kind != Form::InCwdAbsolute || self.below;
        match self.rule.pattern.as_deref() {
            None | Some("*") => true,
            Some(pattern) => {
                form.strip_prefix(pattern)
                    .is_some_and(|rest| match rest.chars().next() {
                        None => true,
                        Some(c) if c.is_whitespace() => true,
                        Some(c) => (c == '/' || pattern.ends_with('/')) && deeper,
                    })
                    || (deeper
                        && form.ends_with(self.suffix)
                        && afford(form.len().saturating_mul(pattern.len()))
                        && glob_matches(form, MatchContext::Freeform, self.matcher))
            }
        }
    }
}

/// Deny wins; an ask is remembered.
struct Verdict<'a> {
    ask: bool,
    /// The 1.0.50 forms and the raw command: the policy checks them itself, so they are never checked here.
    rc: HashSet<&'a str>,
    /// Combination forms already checked.
    seen: HashSet<String>,
    /// While one operand's own forms are checked, the work they have left (round-6 M3); else the decision's budget.
    allowance: Option<usize>,
}

impl Verdict<'_> {
    /// Spend `work` from the operand's allowance (counted against the decision too) or else the decision's budget;
    /// never past either, so the decision's total stays under [`NEW_FORM_CHECKS_CAP`].
    fn spend(&mut self, work: usize) -> bool {
        let Some(left) = &mut self.allowance else {
            return spend_checks(work);
        };
        if out_of_time(work) || work > *left {
            return false;
        }
        *left -= work;
        charge(work);
        true
    }

    fn exhausted(&self) -> bool {
        self.allowance
            .map_or_else(checks_exhausted, |left| out_of_time(0) || left == 0)
    }

    /// Check `form` (of `kind`, see [`RmRule::matches`]) against `rules` unless it is a 1.0.50 form; `Some` ends the
    /// evaluation with a deny.
    fn check<'r, 'p: 'r>(
        &mut self,
        form: &str,
        rules: impl IntoIterator<Item = &'r RmRule<'p>>,
        kind: Form,
    ) -> Option<GateDecision> {
        if self.exhausted() || self.rc.contains(form) {
            return None;
        }
        for rule in rules {
            // Each later rule costs the same: one the work cannot cover ends the loop (round-7 L1).
            if !self.spend(form.len().max(1)) {
                break;
            }
            if rule.matches(form, kind, &mut |work| self.spend(work)) {
                match rule.rule.action {
                    RuleAction::Deny => return Some(GateDecision::Reject(deny_reason(rule.rule))),
                    RuleAction::Ask => self.ask = true,
                    RuleAction::Allow => {}
                }
            }
        }
        None
    }

    /// [`Self::check`] against every rule, once per distinct form.
    fn check_all(
        &mut self,
        form: String,
        rules: &[RmRule<'_>],
        kind: Form,
    ) -> Option<GateDecision> {
        if self.seen.contains(&form) {
            return None;
        }
        let deny = self.check(&form, rules, kind);
        self.seen.insert(form);
        deny
    }
}

/// One `rm` operand: every spelling of it (the written word first) and its absolute paths when it lies in the cwd.
struct Operand {
    index: usize,
    /// The word was expanded (a source spelling), so it is not the same operand as the same text decoded.
    expanded: bool,
    /// The written word, then its 1.0.50 respellings, then the spellings new here.
    all: Vec<String>,
    /// The written word is an absolute path inside the cwd (`/proj/build` in `/proj`), held back like `in_cwd`.
    written_in_cwd: bool,
    in_cwd: Vec<PathBuf>,
}

impl Operand {
    /// Whether spelling `at` of [`Self::all`] is an in-cwd absolute spelling.
    fn in_cwd_absolute(&self, at: usize) -> bool {
        at == 0 && self.written_in_cwd
    }
}

/// Most filesystem jobs ([`off_actor`]) running at once; past it no new form is checked, so a hung filesystem holds
/// at most this many threads. shortcut: one thread per job, upgrade to a pool if `rm` decisions get hot.
const FS_JOBS_CAP: usize = 256;
static FS_JOBS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// After a filesystem job times out no new one starts for this long, so a hung or slow filesystem costs one wait per
/// backoff, not one per `rm` (round-5 M2); the 1.0.50 forms still bind meanwhile.
const FS_BACKOFF: std::time::Duration = std::time::Duration::from_secs(30);

/// Most new-form work in one decision, in bytes of form tested against a rule (a rule test costs about the length of
/// its form); a hard ceiling, past which the rest are skipped (1.0.50 behaviour, round-5 L6, round-7).
const NEW_FORM_CHECKS_CAP: usize = 1 << 25;

/// Most bytes in one new form; a longer one is not built (round-7 backstop), so no buffer outgrows it.
const FORM_CAP: usize = 64 * 1024;

/// Wall-clock backstop on one decision's new-form work (round-7), however that work is accounted: all of it, across
/// every `rm` segment, save the filesystem wait ([`off_actor`], bounded on its own). Past it no new form is checked.
#[cfg(not(test))]
fn new_form_time() -> std::time::Duration {
    std::time::Duration::from_millis(250)
}

/// In tests an hour, so a loaded host does not trip it under the perf witnesses; [`TEST_TRIP_AT`] trips it instead.
#[cfg(test)]
fn new_form_time() -> std::time::Duration {
    std::time::Duration::from_secs(3600)
}

/// Loop iterations between two reads of the clock (a unit of work of [`CLOCK_WORK`] bytes or more reads it at once).
const CLOCK_EVERY: usize = 256;
const CLOCK_WORK: usize = 4096;

/// One decision's bounds on the new forms (round-5 M1, L6; round-7).
#[derive(Clone, Copy)]
struct Bounds {
    /// When its filesystem wait ends (the read-target timeout once, across every `rm` segment).
    fs_deadline: std::time::Instant,
    /// How much new-form work it has spent.
    spent: usize,
    /// The new-form time it has left ([`new_form_time`]); while an `rm` segment runs, the instant that runs out.
    time_left: std::time::Duration,
    running_until: Option<std::time::Instant>,
    /// Loop iterations since the clock was read.
    ticks: usize,
    /// The backstop tripped: no more new-form work in this decision.
    out_of_time: bool,
}

thread_local! {
    static DECISION: std::cell::Cell<Option<Bounds>> = const { std::cell::Cell::new(None) };
}

/// Holds [`DECISION`] for one decision; nested scopes share the outermost one.
pub(crate) struct DecisionScope(bool);

impl Drop for DecisionScope {
    fn drop(&mut self) {
        if self.0 {
            DECISION.with(|decision| decision.set(None));
        }
    }
}

/// Open the decision's bounds unless one is open already on this thread.
pub(crate) fn decision_scope() -> DecisionScope {
    DECISION.with(|decision| {
        if decision.get().is_some() {
            return DecisionScope(false);
        }
        let now = std::time::Instant::now();
        #[cfg(test)]
        let fs_left = TEST_FS_LEFT
            .with(std::cell::Cell::get)
            .unwrap_or_else(fs_budget);
        #[cfg(not(test))]
        let fs_left = fs_budget();
        decision.set(Some(Bounds {
            fs_deadline: now + fs_left,
            spent: 0,
            time_left: new_form_time(),
            running_until: None,
            ticks: 0,
            out_of_time: false,
        }));
        #[cfg(test)]
        SCOPES_OPENED.with(|opened| opened.set(opened.get() + 1));
        DecisionScope(true)
    })
}

/// Spend `work` units of new-form work (a form's bytes per rule test or per form built); `false`, spending nothing,
/// when that would take the decision past [`NEW_FORM_CHECKS_CAP`] or its time is out.
fn spend_checks(work: usize) -> bool {
    if out_of_time(work) || work > checks_left() {
        return false;
    }
    charge(work);
    true
}

/// Count `work` against the decision's new-form work.
fn charge(work: usize) {
    DECISION.with(|decision| {
        if let Some(mut bounds) = decision.get() {
            bounds.spent = bounds.spent.saturating_add(work);
            decision.set(Some(bounds));
        }
    });
}

/// The new-form work the decision has left.
fn checks_left() -> usize {
    DECISION
        .with(std::cell::Cell::get)
        .map_or(NEW_FORM_CHECKS_CAP, |bounds| {
            NEW_FORM_CHECKS_CAP.saturating_sub(bounds.spent)
        })
}

fn checks_exhausted() -> bool {
    out_of_time(0)
        || DECISION.with(|decision| {
            decision
                .get()
                .is_some_and(|bounds| bounds.spent >= NEW_FORM_CHECKS_CAP)
        })
}

/// One loop iteration of new-form work (`work` bytes of it): whether the decision's new-form time is out (the
/// round-7 backstop), the clock read every [`CLOCK_EVERY`] iterations or for a unit of [`CLOCK_WORK`] bytes. Once out,
/// it stays out for the decision.
fn out_of_time(work: usize) -> bool {
    #[cfg(test)]
    TICKS.with(|ticks| ticks.set(ticks.get() + 1));
    DECISION.with(|decision| {
        let Some(mut bounds) = decision.get() else {
            return false;
        };
        if bounds.out_of_time {
            return true;
        }
        bounds.ticks += 1;
        if bounds.ticks >= CLOCK_EVERY || work >= CLOCK_WORK {
            bounds.ticks = 0;
            let now = std::time::Instant::now();
            #[cfg(test)]
            let now = now + TEST_CLOCK_SKEW.with(std::cell::Cell::get);
            if bounds.running_until.is_some_and(|until| now >= until) {
                bounds.out_of_time = true;
                tracing::warn!(
                    "rm gate: new-form work passed its {:?} backstop; respelled rm forms are skipped for this decision",
                    new_form_time()
                );
            }
        }
        decision.set(Some(bounds));
        bounds.out_of_time
    })
}

/// Runs the decision's new-form clock while one `rm` segment's new forms are worked out; what it uses is kept on drop.
struct NewFormClock;

impl NewFormClock {
    fn start() -> Self {
        DECISION.with(|decision| {
            if let Some(mut bounds) = decision.get() {
                bounds.running_until = Some(std::time::Instant::now() + bounds.time_left);
                decision.set(Some(bounds));
            }
        });
        Self
    }

    /// Stop the clock for `waited` (the filesystem wait, bounded on its own).
    fn pause(waited: std::time::Duration) {
        DECISION.with(|decision| {
            if let Some(mut bounds) = decision.get() {
                bounds.running_until = bounds.running_until.map(|until| until + waited);
                decision.set(Some(bounds));
            }
        });
    }
}

impl Drop for NewFormClock {
    fn drop(&mut self) {
        DECISION.with(|decision| {
            if let Some(mut bounds) = decision.get()
                && let Some(until) = bounds.running_until.take()
            {
                bounds.time_left = until.saturating_duration_since(std::time::Instant::now());
                decision.set(Some(bounds));
            }
        });
    }
}

/// What a backoff covers (round-6 M1): the device a job's cwd was on, or, while that is not known, the cwd itself.
#[derive(Clone, PartialEq, Eq, Hash)]
enum FsKey {
    Device(u64),
    Cwd(PathBuf),
}

/// The backoffs running, and the device each cwd a job saw was on.
#[derive(Default)]
struct Backoff {
    until: HashMap<FsKey, std::time::Instant>,
    devices: HashMap<PathBuf, u64>,
}

/// Most cwds whose device is remembered; past it only the cwds on a device in backoff are kept (round-7).
const DEVICES_CAP: usize = 1024;

impl Backoff {
    fn keys(&self, cwd: &Path) -> impl Iterator<Item = FsKey> {
        let device = self.devices.get(cwd).copied().map(FsKey::Device);
        std::iter::once(FsKey::Cwd(cwd.to_path_buf())).chain(device)
    }

    fn holds(&self, cwd: &Path, now: std::time::Instant) -> bool {
        self.keys(cwd)
            .any(|key| self.until.get(&key).is_some_and(|until| now < *until))
    }

    fn learn(&mut self, cwd: &Path, device: Option<u64>) {
        let Some(device) = device else { return };
        if self.devices.len() >= DEVICES_CAP {
            let now = std::time::Instant::now();
            let until = &self.until;
            self.devices.retain(|_, device| {
                until
                    .get(&FsKey::Device(*device))
                    .is_some_and(|until| now < *until)
            });
            // Still full (every entry in active backoff): learn nothing new, so the map stays capped (round-8 L5).
            if self.devices.len() >= DEVICES_CAP && !self.devices.contains_key(cwd) {
                return;
            }
        }
        self.devices.insert(cwd.to_path_buf(), device);
    }
}

/// The filesystem backoffs ([`FS_BACKOFF`]); per test thread in tests, so one test's hang does not skip another's new
/// forms.
fn with_fs_backoff<R>(f: impl FnOnce(&mut Backoff) -> R) -> R {
    #[cfg(not(test))]
    {
        static BACKOFF: std::sync::LazyLock<std::sync::Mutex<Backoff>> =
            std::sync::LazyLock::new(Default::default);
        let mut backoff = BACKOFF
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&mut backoff)
    }
    #[cfg(test)]
    {
        thread_local! {
            static BACKOFF: std::cell::RefCell<Backoff> = std::cell::RefCell::new(Backoff::default());
        }
        BACKOFF.with(|backoff| f(&mut backoff.borrow_mut()))
    }
}

/// The device `cwd` is on (unix `st_dev`); `None` elsewhere or when it cannot be read, so the backoff keys the cwd.
fn device_of(cwd: &Path) -> Option<u64> {
    #[cfg(test)]
    if cwd.ends_with("u50otherdev") {
        return Some(u64::MAX);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(cwd).ok().map(|meta| meta.dev())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// `job` on its own thread, its answer awaited at most until the decision's filesystem deadline (the read-target
/// timeout, `manager/mod.rs`, across the whole decision), so a filesystem that does not answer cannot stall the
/// permission actor; `None` past it (Grok round-4 M, R:169/R:570). A job that times out with (nearly) the whole budget
/// starts a [`FS_BACKOFF`] for its cwd's device (round-5 M1, M2; round-6 M1, M2): one that only had a decision's
/// leftover proves no hang.
fn off_actor<T: Send + 'static>(cwd: &Path, job: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    const NO_DEVICE: u64 = u64::MAX - 1;
    let now = std::time::Instant::now();
    let budget = fs_budget();
    let wait = DECISION
        .with(std::cell::Cell::get)
        .map_or(budget, |bounds| {
            bounds.fs_deadline.saturating_duration_since(now)
        });
    if wait.is_zero() || with_fs_backoff(|backoff| backoff.holds(cwd, now)) {
        return None;
    }
    let device = std::sync::Arc::new(AtomicU64::new(NO_DEVICE));
    let (seen, job_cwd) = (std::sync::Arc::clone(&device), cwd.to_path_buf());
    let thread = std::thread::Builder::new().name("rm-gate-fs".to_owned());
    #[cfg(test)]
    FS_JOBS_STARTED.with(|started| started.set(started.get() + 1));
    let answer = run_job(&FS_JOBS, thread, wait, move || {
        seen.store(device_of(&job_cwd).unwrap_or(NO_DEVICE), Ordering::SeqCst);
        job()
    });
    NewFormClock::pause(now.elapsed());
    let device = Some(device.load(Ordering::SeqCst)).filter(|device| *device != NO_DEVICE);
    match answer {
        Ok(answer) => {
            with_fs_backoff(|backoff| backoff.learn(cwd, device));
            Some(answer)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            if wait * 10 >= budget * 9 {
                with_fs_backoff(|backoff| {
                    backoff.learn(cwd, device);
                    let key = backoff
                        .keys(cwd)
                        .last()
                        .unwrap_or_else(|| FsKey::Cwd(cwd.to_path_buf()));
                    let now = std::time::Instant::now();
                    backoff.until.retain(|_, until| now < *until);
                    backoff.until.insert(key, now + FS_BACKOFF);
                });
                tracing::warn!(
                    cwd = %cwd.display(),
                    "rm gate: the filesystem did not answer within {wait:?}; respelled rm forms on its device are \
                     skipped for {FS_BACKOFF:?}"
                );
            }
            None
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if FS_JOBS.load(Ordering::SeqCst) >= FS_JOBS_CAP && !WARNED.swap(true, Ordering::SeqCst)
            {
                tracing::warn!(
                    "rm gate: {FS_JOBS_CAP} filesystem jobs are still running (a hung filesystem); respelled rm forms \
                     are skipped until one ends"
                );
            }
            None
        }
    }
}

/// `job` on a `thread`, holding one of [`FS_JOBS_CAP`] `running` slots until it ends (a spawn failure or a panic
/// included), awaited for `wait`. `Disconnected` when no slot is free, the spawn fails or the job panics.
fn run_job<T: Send + 'static>(
    running: &'static std::sync::atomic::AtomicUsize,
    thread: std::thread::Builder,
    wait: std::time::Duration,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, std::sync::mpsc::RecvTimeoutError> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let spawned = spawn_slotted(running, FS_JOBS_CAP, thread, move || {
        let _ = tx.send(job());
    });
    if !spawned {
        return Err(std::sync::mpsc::RecvTimeoutError::Disconnected);
    }
    rx.recv_timeout(wait)
}

/// `job` on its own `thread` while fewer than `cap` jobs counted by `running` run, holding a slot until it ends (a
/// spawn failure or a panic included); `false` when it did not start.
fn spawn_slotted(
    running: &'static std::sync::atomic::AtomicUsize,
    cap: usize,
    thread: std::thread::Builder,
    job: impl FnOnce() + Send + 'static,
) -> bool {
    use std::sync::atomic::Ordering;
    struct Slot(&'static std::sync::atomic::AtomicUsize);
    impl Drop for Slot {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    if running.fetch_add(1, Ordering::SeqCst) >= cap {
        running.fetch_sub(1, Ordering::SeqCst);
        return false;
    }
    let slot = Slot(running);
    // On a spawn failure the closure, and the slot in it, is dropped here.
    thread
        .spawn(move || {
            let _slot = slot;
            job();
        })
        .is_ok()
}

/// How long [`off_actor`] waits: the read-target timeout.
#[cfg(not(test))]
fn fs_budget() -> std::time::Duration {
    crate::permission::manager::READ_TARGET_RESOLVE_TIMEOUT
}

/// In tests a minute unless [`TEST_FS_BUDGET`] says otherwise, so a heavily loaded test host does not skip new forms
/// the perf witnesses check.
#[cfg(test)]
fn fs_budget() -> std::time::Duration {
    TEST_FS_BUDGET
        .with(std::cell::Cell::get)
        .unwrap_or(std::time::Duration::from_secs(60))
}

// Test seam: the [`off_actor`] budget on this thread.
#[cfg(test)]
thread_local! {
    pub(super) static TEST_FS_BUDGET: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

// Test seam: decision scopes opened on this thread.
#[cfg(test)]
thread_local! {
    pub(super) static SCOPES_OPENED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
// Test seam: per-operand forms built on this thread.
#[cfg(test)]
thread_local! {
    pub(super) static FORMS_BUILT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
// Test seam: bytes of expanded operand values kept on this thread.
#[cfg(test)]
thread_local! {
    pub(super) static EXPANDED_KEPT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
// Test seams: the longest new form built and the bytes of all of them; new-form loop iterations ([`out_of_time`]
// calls); a skew added to the backstop's clock; the filesystem wait a new decision starts with.
#[cfg(test)]
thread_local! {
    pub(super) static FORM_BYTES_MAX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static FORM_BYTES_TOTAL: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static TICKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static TEST_CLOCK_SKEW: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(std::time::Duration::ZERO) };
    pub(super) static TEST_FS_LEFT: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

/// A per-operand form of `length` bytes is built.
#[cfg(test)]
fn built(length: usize) {
    FORMS_BUILT.with(|built| built.set(built.get() + 1));
    sized(length);
}

/// A new form of `length` bytes is built.
#[cfg(test)]
fn sized(length: usize) {
    FORM_BYTES_MAX.with(|max| max.set(max.get().max(length)));
    FORM_BYTES_TOTAL.with(|total| total.set(total.get() + length));
}
/// Test seam: in a cwd named `u50fold` every operand also gets this many spellings and in-cwd paths, as an
/// unidentifiable leaf with that many case-fold candidates does.
#[cfg(test)]
pub(super) const FOLD_GROUP: usize = 20_000;

/// Test seam: a hang that never ends (a filesystem job for a cwd named `u50fshang`, a `u50hang…` user lookup), so a
/// test's asserts hold however loaded the host is. shortcut: a hung job keeps its thread and [`FS_JOBS`] slot for the
/// test process's life (a handful of tests, far under [`FS_JOBS_CAP`]); release them per test if many more hang.
#[cfg(test)]
fn hang_forever() -> ! {
    loop {
        std::thread::park();
    }
}
// Test seam: filesystem jobs started, and user-lookup waits begun, on this thread.
#[cfg(test)]
thread_local! {
    pub(super) static FS_JOBS_STARTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static LOOKUP_WAITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
/// Test seam: how long a filesystem job for a cwd named `u50fsslow` takes (slow, not hung).
#[cfg(test)]
pub(super) const FS_SLOW: std::time::Duration = std::time::Duration::from_millis(400);

/// The deny or ask verdict of the `Bash(rm …)` rules on `words` (an `rm` argv, wrappers peeled) respelled operand by
/// operand, for the forms new here: `rc_forms` are 1.0.50's (`rm_operand_forms`), which the caller checks itself.
/// `spelled[i]` says `words[i]` is the parser's source spelling of an unpinned word rather than a decoded literal;
/// only such a word is expanded. `None` when no rule matches a new form, or the command is not `rm`.
pub(super) fn rm_operand_gate(
    policy: &CompiledPolicy,
    words: &[String],
    spelled: Option<&[bool]>,
    cwd: &Path,
    rc_forms: &[String],
) -> Option<GateDecision> {
    // A caller outside a decision (tests) gets bounds of its own. The budget and the backstop are per decision, shared
    // by its `rm` segments by design (round-7 M2): one segment may leave the next nothing.
    let _scope = decision_scope();
    let _clock = NewFormClock::start();
    let verdict = new_form_verdict(policy, words, spelled, cwd, rc_forms);
    // Past the backstop no new form escalates (1.0.50 behaviour); the 1.0.50 forms bind on their own.
    let out_of_time =
        DECISION.with(|decision| decision.get().is_some_and(|bounds| bounds.out_of_time));
    if out_of_time { None } else { verdict }
}

/// [`rm_operand_gate`] inside the decision's bounds.
fn new_form_verdict(
    policy: &CompiledPolicy,
    words: &[String],
    spelled: Option<&[bool]>,
    cwd: &Path,
    rc_forms: &[String],
) -> Option<GateDecision> {
    // A decision already out of time does no more new-form work, not even the rule scan (round-8 H2).
    if out_of_time(0) {
        return None;
    }
    let head = words.first()?;
    if normalized_command_head(words).as_deref() != Some("rm") {
        return None;
    }
    let mut heads = vec![head.as_str()];
    if head != "rm" {
        heads.push("rm");
    }
    let home = tilde_home();
    if rm_rules(policy, &heads, home.as_deref(), &[]).is_empty() {
        return None;
    }
    let dollar_home = dollar_home();
    let tilde = tilde_value(home.as_deref());

    // The option words as written, and once each in first-seen order (rm options are a set) up to a bound: the
    // per-operand forms take the bounded spelling, so a repeated `-f` costs nothing per operand (round-3 R3-1).
    let mut written_options = String::new();
    let mut canonical_options = String::new();
    let mut seen_options: HashSet<&str> = HashSet::new();
    let (mut recursive, mut force) = (false, false);
    let mut inputs: Vec<(usize, String, Option<String>)> = Vec::new();
    let mut options_done = false;
    for (index, word) in words.iter().enumerate().skip(1) {
        if out_of_time(word.len()) {
            return None;
        }
        if !options_done && word.starts_with('-') {
            if word == "--" {
                options_done = true;
            } else if let Some(long) = word.strip_prefix("--") {
                // GNU accepts any unambiguous prefix (`--rec`, `--f`); no other rm option starts with r or f.
                recursive |= !long.is_empty() && "recursive".starts_with(long);
                force |= !long.is_empty() && "force".starts_with(long);
            } else {
                recursive |= word.contains(['r', 'R']);
                force |= word.contains('f');
            }
            if seen_options.insert(word.as_str())
                && canonical_options.len() + word.len() < OPTIONS_CAP
            {
                canonical_options.push_str(word);
                canonical_options.push(' ');
            }
            written_options.push_str(word);
            written_options.push(' ');
            continue;
        }
        let expanded = spelled
            .and_then(|spelled| spelled.get(index))
            .copied()
            .unwrap_or(false)
            .then(|| expand_word(word, cwd, tilde.as_deref(), dollar_home.as_deref()))
            .flatten()
            // Each kept value is charged to the decision's budget, so all of them stay under its cap (round-9 M):
            // past it a word is left unexpanded, no new form of it.
            .filter(|value| spend_checks(value.len()));
        #[cfg(test)]
        if let Some(value) = &expanded {
            EXPANDED_KEPT.with(|kept| kept.set(kept.get() + value.len()));
        }
        inputs.push((index, word.clone(), expanded));
    }
    if inputs.is_empty() {
        return None;
    }
    // The filesystem facts (physical cwd, symlinks, on-disk case) off the actor, bounded; past the bound no new form.
    let job_cwd = cwd.to_path_buf();
    let job_home = home.clone();
    let (roots, operands) = off_actor(cwd, move || {
        #[cfg(test)]
        if job_cwd.ends_with("u50fshang") {
            hang_forever();
        } else if job_cwd.ends_with("u50fsslow") {
            std::thread::sleep(FS_SLOW);
        }
        let base = RuleBase::new(&job_cwd);
        let roots: Vec<PathBuf> = std::iter::once(base.lexical_normalized.clone())
            .chain(base.resolved_physical())
            .collect();
        let mut fs = DiskFs::default();
        let operands: Vec<Operand> = inputs
            .iter()
            .map(|(index, word, expanded)| {
                let home = job_home.as_deref();
                operand(
                    *index,
                    word,
                    expanded.as_deref(),
                    &job_cwd,
                    &roots,
                    home,
                    &mut fs,
                )
            })
            .collect();
        #[cfg(test)]
        let operands = {
            let mut operands = operands;
            if job_cwd.ends_with("u50fold") {
                for operand in &mut operands {
                    for n in 0..FOLD_GROUP {
                        operand.all.push(format!("sEcReT{n}"));
                        operand.in_cwd.push(job_cwd.join(format!("SeCrEt{n}")));
                    }
                }
            }
            operands
        };
        (roots, operands)
    })?;
    let rules = rm_rules(policy, &heads, home.as_deref(), &roots);
    let mut prefixes = option_prefixes(&canonical_options, recursive, force);
    // The verbatim option text too, as 1.0.50 put it before each operand, while that stays linear in the argv.
    if operands.len().saturating_mul(written_options.len()) <= WRITTEN_PREFIX_BUDGET
        && !prefixes.contains(&written_options)
    {
        prefixes.insert(0, written_options);
    }
    let raw = words.join(" ");
    let mut verdict = Verdict {
        ask: false,
        rc: rc_forms
            .iter()
            .map(String::as_str)
            .chain([raw.as_str()])
            .collect(),
        seen: HashSet::new(),
        allowance: None,
    };

    // Each operand alone, under each head and option spelling, so `rm -f keep ./secret` reads as `rm secret`. A rule is
    // tried only under a head and option text its literal prefix agrees with, and a repeated operand only once.
    // Each lead also keeps the rules naming a directory, the only ones an in-cwd path is tried against (round-7 M1).
    let lead: Vec<(String, Vec<&RmRule<'_>>, Vec<&RmRule<'_>>)> = heads
        .iter()
        .flat_map(|head| {
            prefixes
                .iter()
                .map(move |prefix| format!("{head} {prefix}"))
        })
        .map(|lead| {
            let agree = rules
                .iter()
                .take_while(|_| !out_of_time(0))
                .filter(|rule| rule.literal.starts_with(&lead) || lead.starts_with(rule.literal))
                .collect::<Vec<_>>();
            let scoped = agree
                .iter()
                .copied()
                .filter(|rule| rule.dir.is_some())
                .collect();
            (lead, agree, scoped)
        })
        .filter(|(_, agree, _)| !agree.is_empty())
        .collect();
    let mut done: HashSet<(&str, bool)> = HashSet::new();
    let mut form = String::new();
    for (at_operand, operand) in operands.iter().enumerate() {
        if out_of_time(0) {
            return None;
        }
        if !done.insert((words[operand.index].as_str(), operand.expanded)) {
            continue;
        }
        // A fair share of what is left, so operands before it cannot starve it (round-6 M3) and what they leave unused
        // passes on; no floor, so the decision never passes the cap (round-7). A share under one form checks none.
        verdict.allowance = Some(checks_left() / (operands.len() - at_operand));
        for (lead, agree, scoped) in &lead {
            if verdict.exhausted() {
                break;
            }
            for (at, spelling) in operand.all.iter().enumerate() {
                let length = lead.len() + spelling.len();
                if length > FORM_CAP {
                    if out_of_time(0) {
                        break;
                    }
                    continue;
                }
                // Each form is charged before it is built, so none is built once the work is spent (round-6 H2).
                if !verdict.spend(length) {
                    break;
                }
                #[cfg(test)]
                built(length);
                form.clear();
                form.push_str(lead);
                form.push_str(spelling);
                if let Some(deny) = verdict.check(
                    &form,
                    agree.iter().copied(),
                    Form::of(operand.in_cwd_absolute(at)),
                ) {
                    return Some(deny);
                }
            }
            // An in-cwd operand's absolute spelling (a new form), only against a rule written for a directory that
            // holds it. Work the allowance cannot cover ends the operand's paths (round-7 M1).
            'paths: for path in &operand.in_cwd {
                if scoped.is_empty() || verdict.exhausted() {
                    break;
                }
                // `~/` and the path at most.
                let length = lead.len() + 2 + path.as_os_str().len();
                for rule in scoped {
                    let Some(dir) = &rule.dir else { continue };
                    // The prefilter costs about the rule directory's length (round-6 L4), building the form its
                    // length, each charged first (round-6 H2).
                    if !verdict.spend(dir.path.as_os_str().len().max(1)) {
                        break 'paths;
                    }
                    if !path.starts_with(&dir.path) || length > FORM_CAP {
                        continue;
                    }
                    if !verdict.spend(length) {
                        break 'paths;
                    }
                    let (tilde, text) = if dir.tilde {
                        let Some(rel) = home
                            .as_deref()
                            .and_then(|home| path.strip_prefix(home).ok())
                        else {
                            continue;
                        };
                        ("~/", path_match_string(rel))
                    } else {
                        ("", path_match_string(path))
                    };
                    // A non-UTF-8 path's lossy text can be up to 3x its bytes: capped and charged as converted (round-8 L4).
                    let converted = lead.len() + tilde.len() + text.len();
                    if converted > FORM_CAP {
                        continue;
                    }
                    if converted > length && !verdict.spend(converted - length) {
                        break 'paths;
                    }
                    #[cfg(test)]
                    built(converted);
                    form.clear();
                    form.push_str(lead);
                    form.push_str(tilde);
                    form.push_str(&text);
                    if let Some(deny) =
                        verdict.check(&form, std::iter::once(*rule), Form::InCwdAbsolute)
                    {
                        return Some(deny);
                    }
                }
            }
        }
    }

    // The rank and combination forms take only what the decision has left.
    verdict.allowance = None;

    // Every operand respelled at once: one form per rank (an operand with fewer spellings keeps its last), in place and
    // under each head and option spelling. Also for one operand: the in-place form keeps an option written after it
    // (`rm ./secret -f` as `rm secret -f`). Each form is built in a reused buffer and not kept, so memory stays linear
    // in the argv (round-3 L4).
    let mut in_place = String::new();
    let mut operands_text = String::new();
    let ranks = operands
        .iter()
        .map(|operand| operand.all.len())
        .max()
        .unwrap_or(0);
    // The word rank `rank` puts at `index`, and whether it is an in-cwd absolute spelling.
    fn at_rank<'a>(
        words: &'a [String],
        rank: usize,
        index: usize,
        operand: Option<&'a Operand>,
    ) -> (&'a str, bool) {
        match operand.and_then(|operand| Some((operand, operand.all.len().checked_sub(1)?))) {
            Some((operand, last)) => {
                let at = rank.min(last);
                (operand.all[at].as_str(), operand.in_cwd_absolute(at))
            }
            None => (words[index].as_str(), false),
        }
    }
    for rank in 0..ranks {
        // Each rank's forms are sized first (a pass over the argv, charged per word), then charged their own bytes, the
        // selected spellings' lengths, before they are built (round-7 H: an expanded spelling can be far longer than
        // its word). A form over [`FORM_CAP`] is not built.
        if !spend_checks(words.len()) {
            break;
        }
        let (mut in_place_len, mut operands_len, mut first) = (0usize, 0usize, true);
        let mut next = operands.iter().peekable();
        for index in 0..words.len() {
            if out_of_time(0) {
                return None;
            }
            let operand = next.next_if(|operand| operand.index == index);
            let (text, _) = at_rank(words, rank, index, operand);
            if operand.is_some() {
                operands_len += text.len() + usize::from(!first);
                first = false;
            }
            in_place_len += text.len() + usize::from(index > 0);
        }
        let in_place_fits = in_place_len <= FORM_CAP;
        let operands_fit = lead
            .iter()
            .any(|(lead, ..)| lead.len() + operands_len <= FORM_CAP);
        if !in_place_fits && !operands_fit {
            continue;
        }
        let cost = (if in_place_fits { in_place_len } else { 0 })
            + (if operands_fit { operands_len } else { 0 });
        if !spend_checks(cost) {
            break;
        }
        in_place.clear();
        operands_text.clear();
        let (mut absolute, mut first) = (false, true);
        let mut next = operands.iter().peekable();
        for index in 0..words.len() {
            if out_of_time(0) {
                return None;
            }
            let operand = next.next_if(|operand| operand.index == index);
            let (text, is_absolute) = at_rank(words, rank, index, operand);
            absolute |= is_absolute;
            if operands_fit && operand.is_some() {
                if !first {
                    operands_text.push(' ');
                }
                first = false;
                operands_text.push_str(text);
            }
            if in_place_fits {
                if index > 0 {
                    in_place.push(' ');
                }
                in_place.push_str(text);
            }
        }
        #[cfg(test)]
        sized(in_place.len().max(operands_text.len()));
        if in_place_fits && let Some(deny) = verdict.check(&in_place, &rules, Form::of(absolute)) {
            return Some(deny);
        }
        for (lead, agree, _) in &lead {
            let length = lead.len() + operands_len;
            if length > FORM_CAP {
                continue;
            }
            if !spend_checks(length) {
                break;
            }
            #[cfg(test)]
            sized(length);
            form.clear();
            form.push_str(lead);
            form.push_str(&operands_text);
            if let Some(deny) = verdict.check(&form, agree.iter().copied(), Form::of(absolute)) {
                return Some(deny);
            }
        }
    }
    if operands.len() > 1
        && let Some(deny) = check_combinations(words, &operands, &rules, &mut verdict)
    {
        return Some(deny);
    }
    verdict.ask.then_some(GateDecision::AskRuleMatch)
}

/// `HOME` as the tool shell inherits it (the process environment).
fn env_home() -> Option<OsString> {
    #[cfg(test)]
    if let Some(home) = TEST_HOME.with(|home| home.borrow().clone()) {
        return home;
    }
    std::env::var_os("HOME")
}

// Test seam: `Some(value)` stands in for `env_home` on this thread (`Some(None)`: `HOME` unset).
#[cfg(test)]
thread_local! {
    pub(super) static TEST_HOME: std::cell::RefCell<Option<Option<OsString>>> =
        const { std::cell::RefCell::new(None) };
}

/// `HOME` unset: bash's `~` then takes the user database's home (set but empty, `~` is empty).
fn home_unset() -> bool {
    env_home().is_none()
}

/// `~` as bash expands it, as a directory: `HOME`, or when it is unset the user database's home (round-3 R3-8); `None`
/// when `HOME` is set but empty (`~` is then the empty string, see [`tilde_value`]; round-5: never the database's home).
/// The database is only read here from what [`prefetch_tilde_users`] looked up off the actor; not looked up (yet, or
/// in time) means no home, so `~` stays literal (Grok round-4 H).
fn tilde_home() -> Option<PathBuf> {
    match env_home() {
        Some(home) if home.is_empty() => None,
        Some(home) => Some(PathBuf::from(home)),
        None => user_home_dir(SELF).map(PathBuf::from),
    }
}

/// What a leading `~` expands to in an `rm` operand: [`tilde_home`], or nothing with `HOME` set but empty (bash: `rm
/// ~/x` removes `/x`).
fn tilde_value(home: Option<&Path>) -> Option<PathBuf> {
    match env_home() {
        Some(env) if env.is_empty() => Some(PathBuf::new()),
        _ => home.map(Path::to_path_buf),
    }
}

/// `$HOME` as bash expands it: the variable alone, empty when unset, never the user database (Astra round-4 H3:
/// with `HOME` unset `rm "$HOME/secret"` removes `/secret`). `None` (not pinned) for a value that is not UTF-8.
fn dollar_home() -> Option<String> {
    dollar_home_from(env_home())
}

fn dollar_home_from(env: Option<OsString>) -> Option<String> {
    match env {
        Some(home) => home.into_string().ok(),
        None => Some(String::new()),
    }
}

/// The current user's home as `~` names it (see [`tilde_home`]), for a caller off the permission actor (`@file`
/// mentions): with `HOME` unset the user database is asked on the blocking pool for at most the `~name` budget, the
/// answer kept for the process; `None` past it, so `~` stays literal.
pub async fn tilde_home_bounded() -> Option<PathBuf> {
    // As `@file` resolved `~` in 1.0.50 (`std::env::home_dir`): an empty `HOME` counts as unset.
    if let Some(home) = env_home().filter(|home| !home.is_empty()) {
        return Some(PathBuf::from(home));
    }
    prefetch_users(vec![SELF.to_owned()]).await;
    user_home_dir(SELF).map(PathBuf::from)
}

/// The source-spelling flags of `inner` (the peeled argv) when it is a suffix of `raw` and `spelled` covers `raw`;
/// `None` otherwise, so every word then counts as decoded and nothing is expanded.
pub(super) fn suffix_flags<'a>(
    raw: &[String],
    spelled: &'a [bool],
    inner: &[String],
) -> Option<&'a [bool]> {
    (spelled.len() == raw.len() && raw.ends_with(inner))
        .then(|| &spelled[raw.len() - inner.len()..])
}

/// Item 8: spellings mixed across operands (`rm ./secret /cwd/other` as `rm secret other`), in mixed-radix order,
/// bounded by [`COMBO_CAP`] and [`COMBO_BYTES_CAP`].
fn check_combinations(
    words: &[String],
    operands: &[Operand],
    rules: &[RmRule<'_>],
    verdict: &mut Verdict,
) -> Option<GateDecision> {
    let varying: Vec<&Operand> = operands
        .iter()
        .filter(|operand| operand.all.len() > 1)
        .collect();
    if varying.is_empty() {
        return None;
    }
    let mut digits = vec![0usize; varying.len()];
    let mut bytes = 0usize;
    // The argv's own length; a combination swaps each varying word for its selected spelling.
    let argv_bytes: usize = words
        .iter()
        .map(|word| word.len() + 1)
        .sum::<usize>()
        .saturating_sub(1);
    for _ in 0..COMBO_CAP {
        // Sizing a combination costs a pass over the varying operands; building it its own bytes, the selected
        // spellings' lengths, each charged first (round-7 H). One over [`FORM_CAP`] is not built.
        if !spend_checks(varying.len()) {
            return None;
        }
        let mut length = argv_bytes;
        for (operand, digit) in varying.iter().zip(&digits) {
            if out_of_time(0) {
                return None;
            }
            length = length - words[operand.index].len() + operand.all[*digit].len();
        }
        if length <= FORM_CAP {
            if !spend_checks(length) {
                return None;
            }
            let mut form = String::with_capacity(length);
            let mut absolute = false;
            let mut next = varying.iter().zip(&digits).peekable();
            for (index, word) in words.iter().enumerate() {
                if out_of_time(0) {
                    return None;
                }
                let mut text = word.as_str();
                if let Some((operand, digit)) = next.next_if(|(operand, _)| operand.index == index)
                {
                    text = &operand.all[*digit];
                    absolute |= operand.in_cwd_absolute(*digit);
                }
                if index > 0 {
                    form.push(' ');
                }
                form.push_str(text);
            }
            #[cfg(test)]
            sized(form.len());
            bytes += form.len();
            let over = bytes > COMBO_BYTES_CAP;
            // The form that crosses the cap is still checked; only the ones after it are not.
            if let Some(deny) = verdict.check_all(form, rules, Form::of(absolute)) {
                return Some(deny);
            }
            if over {
                return None;
            }
        }
        // Next combination; done after the last.
        let mut position = 0;
        loop {
            let digit = digits.get_mut(position)?;
            *digit += 1;
            if *digit < varying[position].all.len() {
                break;
            }
            *digit = 0;
            position += 1;
        }
    }
    None
}

/// The option words as written, none, and the `-r`/`-f` spellings the command's options amount to (`-R`, `--recursive`
/// and `-r` are one option), so `Bash(rm secret*)` matches `rm -f secret` and `Bash(rm -rf /*)` matches
/// `rm -r -f /x`. Each prefix ends with a space unless empty.
fn option_prefixes(written: &str, recursive: bool, force: bool) -> Vec<String> {
    let mut prefixes = vec![written.to_owned(), String::new()];
    if recursive {
        prefixes.extend(["-r ", "-R "].map(String::from));
    }
    if force {
        prefixes.push("-f ".to_owned());
    }
    if recursive && force {
        prefixes.extend(["-rf ", "-fr ", "-Rf ", "-fR ", "-r -f ", "-f -r "].map(String::from));
    }
    let mut seen = HashSet::new();
    prefixes.retain(|prefix| seen.insert(prefix.clone()));
    prefixes
}

/// The deny and ask rules a form starting with one of `heads` can match, for a cwd whose logical and physical
/// spellings are `roots`.
fn rm_rules<'a>(
    policy: &'a CompiledPolicy,
    heads: &[&str],
    home: Option<&Path>,
    roots: &[PathBuf],
) -> Vec<RmRule<'a>> {
    policy
        .config
        .rules
        .iter()
        .zip(&policy.matchers)
        // Past the backstop the scan stops: a decision out of time keeps no verdict (round-8 H2).
        .take_while(|_| !out_of_time(0))
        .filter(|(rule, _)| {
            matches!(rule.action, RuleAction::Deny | RuleAction::Ask)
                && matches!(rule.tool, ToolFilter::Bash | ToolFilter::Any)
        })
        .filter_map(|(rule, matcher)| {
            let pattern = rule.pattern.as_deref().unwrap_or("").trim_start();
            let literal = &pattern[..pattern.find(['*', '?', '[']).unwrap_or(pattern.len())];
            let suffix = &pattern[pattern.rfind(['*', '?', '[', ']']).map_or(0, |at| at + 1)..];
            let reachable = heads
                .iter()
                .any(|head| literal.starts_with(head) || head.starts_with(literal));
            reachable.then(|| RmRule {
                rule,
                matcher: matcher.as_ref(),
                literal,
                suffix,
                dir: rule_dir(pattern, home),
                below: names_a_scoped_path(literal, roots, home),
            })
        })
        .collect()
}

/// Item 4: the directory a rule's last literal path names (`/proj` for `rm /proj/secret*`, `~/` expanded), when an
/// in-cwd operand may be matched by its absolute spelling against it. Which of those forms may match is
/// [`RmRule::matches`]'s path-boundary rule alone.
fn rule_dir(pattern: &str, home: Option<&Path>) -> Option<RuleDir> {
    let literal = &pattern[..pattern.find(['*', '?', '[']).unwrap_or(pattern.len())];
    let start = literal
        .char_indices()
        .rfind(|(_, c)| c.is_whitespace())
        .map_or(0, |(at, c)| at + c.len_utf8());
    let token = &literal[start..];
    let dir = &token[..token.rfind('/')?];
    let (path, tilde) = match dir.strip_prefix('~') {
        Some(after) if after.is_empty() || after.starts_with('/') => {
            (home?.join(after.trim_start_matches('/')), true)
        }
        Some(_) => return None,
        None if dir.is_empty() => (PathBuf::from("/"), false),
        None if dir.starts_with('/') => (PathBuf::from(dir), false),
        None => return None,
    };
    Some(RuleDir {
        path: normalize_lexically(&path),
        tilde,
    })
}

/// Whether an in-cwd operand's absolute spelling may match a rule past a `/` or through a wildcard: only when the path
/// the rule names (the last word of `literal`, the pattern before its first wildcard, `~` expanded and relative to the
/// cwd) lies strictly inside the cwd or outside its ancestry, and is not `/`, the home directory or an ancestor of it,
/// nor a string prefix of one of those (`/pro` of `/proj`, round-4 M4). A rule naming the cwd, one of its ancestors
/// (logical or physical), `/` or a home ancestor, or naming nothing past the command and its options, would otherwise
/// reach every local `rm`: `Bash(rm -rf <cwd>)`, `Bash(rm -rf ~)`, `Bash(rm -rf <cwd>/?*)` or `Bash(rm -rf /pro*)`
/// against `rm -rf build` (round-3 HIGH-1, M2).
fn names_a_scoped_path(literal: &str, roots: &[PathBuf], home: Option<&Path>) -> bool {
    let Some((at, c)) = literal.char_indices().rfind(|(_, c)| c.is_whitespace()) else {
        return false;
    };
    let token = &literal[at + c.len_utf8()..];
    if token.is_empty() || token.starts_with('-') {
        return false;
    }
    let path = match token.strip_prefix('~') {
        Some(after) if after.is_empty() || after.starts_with('/') => match home {
            Some(home) => home.join(after.trim_start_matches('/')),
            None => return false,
        },
        Some(_) => return false,
        None => roots
            .first()
            .map_or_else(|| PathBuf::from(token), |cwd| cwd.join(token)),
    };
    let path = normalize_lexically(&path);
    let text = path.to_string_lossy();
    // A string prefix covers a component prefix: the cwd, its ancestors and the home ancestors all start with `text`.
    path.parent().is_some()
        && !roots
            .iter()
            .map(PathBuf::as_path)
            .chain(home)
            .any(|held| held.to_string_lossy().starts_with(&*text))
}

/// The filesystem facts an operand's spellings need, behind a trait so a test can model a case-insensitive volume.
trait OperandFs {
    /// `Some(is_symlink)` when `path` names an entry (the final component not followed).
    fn entry(&mut self, path: &Path) -> Option<bool>;
    /// `path` with every symlink followed, in its on-disk spelling (the `read_file` resolution).
    fn resolve(&mut self, path: &Path) -> Option<PathBuf>;
    /// `name` in the case `dir` lists it under (more than one spelling when that cannot be told apart), never empty.
    fn leaf_case(&mut self, dir: &Path, name: &OsStr) -> Vec<OsString>;
}

/// [`OperandFs`] on the real filesystem, each answer cached for the command.
#[derive(Default)]
struct DiskFs {
    resolved: HashMap<PathBuf, Option<PathBuf>>,
    listings: HashMap<PathBuf, DirIndex>,
}

impl OperandFs for DiskFs {
    fn entry(&mut self, path: &Path) -> Option<bool> {
        std::fs::symlink_metadata(path)
            .ok()
            .map(|meta| meta.file_type().is_symlink())
    }

    fn resolve(&mut self, path: &Path) -> Option<PathBuf> {
        self.resolved
            .entry(path.to_path_buf())
            .or_insert_with(|| resolve_following_symlinks(path))
            .clone()
    }

    fn leaf_case(&mut self, dir: &Path, name: &OsStr) -> Vec<OsString> {
        let index = self.listings.entry(dir.to_path_buf()).or_insert_with(|| {
            DirIndex::new(
                std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e.ok().map(|e| e.file_name())),
            )
        });
        let leaves = index.leaf(name, |entry| file_identity(&dir.join(entry)));
        if leaves.is_empty() {
            vec![name.to_os_string()]
        } else {
            leaves
        }
    }
}

/// One operand's spellings: the 1.0.50 ones for the written word, then its on-disk spelling (case on a
/// case-insensitive volume, as `read_file` resolves a path) and the spellings of its expanded value, each relative to
/// the cwd when it lies there and absolute (and `~/…` under the home directory) otherwise.
fn operand(
    index: usize,
    word: &str,
    expanded: Option<&str>,
    cwd: &Path,
    roots: &[PathBuf],
    home: Option<&Path>,
    fs: &mut dyn OperandFs,
) -> Operand {
    let base = rm_operand_spellings(word, cwd, roots, &mut |path| fs.resolve(path));
    let mut all: Vec<String> = std::iter::once(word.to_owned()).chain(base).collect();
    let written_in_cwd = word.starts_with('/')
        && roots
            .iter()
            .any(|root| normalize_lexically(Path::new(word)).starts_with(root));
    let mut in_cwd = Vec::new();
    for (value, is_written) in
        std::iter::once((word, true)).chain(expanded.map(|value| (value, false)))
    {
        let written = cwd.join(value);
        let leaf = (!value.ends_with('/'))
            .then(|| fs.entry(&written))
            .flatten();
        let existing_file = leaf == Some(false);
        let leaf_link = leaf == Some(true);
        // The 1.0.50 spellings already hold the written word's parent-resolved form; what is new for it is the whole
        // path resolved, which only differs for an existing file that is not a link.
        let physical: Vec<PathBuf> = if existing_file || (value.ends_with('/') && !is_written) {
            fs.resolve(&written).into_iter().collect()
        } else if leaf_link {
            // `rm` unlinks the link itself: follow only the parent, and take the link's own name in its on-disk case.
            match (written.parent(), written.file_name()) {
                (Some(parent), Some(name)) => fs
                    .resolve(parent)
                    .map(|parent| {
                        fs.leaf_case(&parent, name)
                            .into_iter()
                            .map(|name| parent.join(name))
                            .collect()
                    })
                    .unwrap_or_default(),
                _ => Vec::new(),
            }
        } else if is_written {
            Vec::new()
        } else {
            // `rm` unlinks a final-component symlink (or nothing) itself: only its parent is followed.
            match (written.parent(), written.file_name()) {
                (Some(parent), Some(name)) => fs.resolve(parent).map(|parent| parent.join(name)),
                _ => fs.resolve(&written),
            }
            .into_iter()
            .collect()
        };
        let candidates = std::iter::once(normalize_lexically(&written)).chain(
            physical
                .iter()
                .map(|physical| normalize_lexically(physical)),
        );
        for absolute in candidates {
            let relative: Vec<String> = roots
                .iter()
                .filter_map(|root| absolute.strip_prefix(root).ok())
                .map(|relative| {
                    if relative.as_os_str().is_empty() {
                        ".".to_owned()
                    } else {
                        path_match_string(relative)
                    }
                })
                .collect();
            let spellings: Vec<String> = if relative.is_empty() {
                let tilde = home
                    .and_then(|home| absolute.strip_prefix(home).ok())
                    .map(|rel| {
                        // The home directory itself is `~`, as a rule names it (round-4 M1).
                        if rel.as_os_str().is_empty() {
                            "~".to_owned()
                        } else {
                            format!("~/{}", path_match_string(rel))
                        }
                    });
                std::iter::once(path_match_string(&absolute))
                    .chain(tilde)
                    .collect()
            } else {
                // The home directory is `~` in the cwd too, so `Bash(rm -rf ~)` reaches `rm -rf $HOME` run at home.
                let home_itself = (home == Some(absolute.as_path())).then(|| "~".to_owned());
                if !in_cwd.contains(&absolute) {
                    in_cwd.push(absolute);
                }
                relative.into_iter().chain(home_itself).collect()
            };
            for spelling in spellings {
                if !all.contains(&spelling) {
                    all.push(spelling);
                }
            }
        }
    }
    Operand {
        index,
        expanded: expanded.is_some(),
        all,
        written_in_cwd,
        in_cwd,
    }
}

/// The value bash gives one source word, when its only expansions are a leading `~`, `~+`, `~-` or `~name` (unquoted,
/// alone or before an unquoted `/`) and `$HOME`, `${HOME}`, `$PWD` or `${PWD}`, quoted or not. Quotes are removed and
/// escapes folded as bash does. `~-` stays literal: its value is the tool shell's `OLDPWD`, which the request does not
/// carry, and Fuigo's own would be a guess (round-3 L2). `None` for anything else bash would rewrite (another
/// expansion, a glob, braces, a split unquoted value), so nothing is guessed. Also `None` (no new form for the word)
/// once the value would pass [`FORM_CAP`] or the decision's new-form time is out (round-8 M1): a word of repeated
/// `$PWD` cannot grow past it.
fn expand_word(
    source: &str,
    cwd: &Path,
    home: Option<&Path>,
    dollar_home: Option<&str>,
) -> Option<String> {
    // Append `text`, never letting the buffer (its capacity included) pass FORM_CAP.
    fn append(out: &mut String, text: &str) -> Option<()> {
        let len = out.len() + text.len();
        if len > FORM_CAP {
            return None;
        }
        if len > out.capacity() {
            out.reserve_exact(len.max(out.capacity() * 2).min(FORM_CAP) - out.len());
        }
        out.push_str(text);
        Some(())
    }
    let push = |out: &mut String, ch: char| append(out, ch.encode_utf8(&mut [0; 4]));
    let cwd = cwd.to_str()?;
    let home = home.and_then(Path::to_str);
    let mut out = String::new();
    let mut rest = source;
    if let Some(after) = source.strip_prefix('~') {
        let end = after.find('/').unwrap_or(after.len());
        let user_home;
        append(
            &mut out,
            match &after[..end] {
                "" => home?,
                "+" => cwd,
                "-" => "~-",
                name => {
                    user_home = user_home_dir(name)?;
                    user_home.as_str()
                }
            },
        )?;
        rest = &after[end..];
    }
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if out_of_time(0) {
            return None;
        }
        match ch {
            '\\' => match chars.next()? {
                '\n' => {}
                next => push(&mut out, next)?,
            },
            '\'' => loop {
                if out_of_time(0) {
                    return None;
                }
                match chars.next()? {
                    '\'' => break,
                    next => push(&mut out, next)?,
                }
            },
            '"' => loop {
                if out_of_time(0) {
                    return None;
                }
                match chars.next()? {
                    '"' => break,
                    '\\' => match chars.next()? {
                        next @ ('$' | '`' | '"' | '\\') => push(&mut out, next)?,
                        '\n' => {}
                        next => {
                            push(&mut out, '\\')?;
                            push(&mut out, next)?;
                        }
                    },
                    '$' => append(&mut out, variable(&mut chars, cwd, dollar_home)?)?,
                    '`' => return None,
                    next => push(&mut out, next)?,
                }
            },
            '$' => {
                let value = variable(&mut chars, cwd, dollar_home)?;
                // Unquoted, the value is split on IFS and globbed: only a value neither can change is pinned. An
                // empty one adds nothing (`$HOME/x` with `HOME` unset is `/x`).
                if value.contains([' ', '\t', '\n', '*', '?', '[', '{', '}']) {
                    return None;
                }
                append(&mut out, value)?;
            }
            '`' | '*' | '?' | '[' | '{' => return None,
            next => push(&mut out, next)?,
        }
    }
    // A word that expands to nothing is no operand (unquoted) or an empty one: neither names a path.
    (!out.is_empty()).then_some(out)
}

/// `~name` homes from the user database (and the current user's, under [`SELF`]). They are looked up on the blocking
/// pool before the actor decides ([`prefetch_tilde_users`], at most [`USER_LOOKUP_BUDGET`] per request) and only read
/// during a decision; a name not answered in time stays literal (as in 1.0.50).
static USER_HOMES: std::sync::LazyLock<std::sync::Mutex<HashMap<String, Known>>> =
    std::sync::LazyLock::new(Default::default);

/// What the user database said about one name.
enum Known {
    /// Kept for the process.
    Home(String),
    /// No home, or no answer within the budget: not asked again until [`MISS_TTL`] has passed (Grok round-4 M), so a
    /// user created later is still seen (round-3 L3).
    Miss(std::time::Instant),
}

const MISS_TTL: std::time::Duration = std::time::Duration::from_secs(30);
/// The key of the current user's own home (`~` with `HOME` unset); no login name is empty.
const SELF: &str = "";
/// Most names held, and most looked up for one command; a name past either stays literal (as in 1.0.50).
const USER_HOMES_CAP: usize = 4096;
const USERS_PER_COMMAND: usize = 64;

/// `~name`: the home directory the user database gave `name` when it was prefetched; `None` (no form, the word stays
/// literal) for an unknown, timed-out or not yet looked-up user.
fn user_home_dir(name: &str) -> Option<String> {
    match USER_HOMES.lock().ok()?.get(name)? {
        Known::Home(home) => Some(home.clone()),
        Known::Miss(_) => None,
    }
}

/// `name` was answered, or missed less than [`MISS_TTL`] ago: nothing to look up.
fn known(cache: &HashMap<String, Known>, name: &str) -> bool {
    match cache.get(name) {
        Some(Known::Home(_)) => true,
        Some(Known::Miss(at)) => at.elapsed() < MISS_TTL,
        None => false,
    }
}

/// Remember what the database said about `name`; a miss never replaces a home found.
/// A full cache drops its expired misses first, and always has room for the current user (round-5).
fn remember(name: &str, answer: Known) {
    let Ok(mut cache) = USER_HOMES.lock() else {
        return;
    };
    if cache.len() >= USER_HOMES_CAP && !cache.contains_key(name) {
        cache.retain(|_, known| !matches!(known, Known::Miss(at) if at.elapsed() >= MISS_TTL));
    }
    if (cache.len() < USER_HOMES_CAP || name == SELF || cache.contains_key(name))
        && !(matches!(answer, Known::Miss(_)) && matches!(cache.get(name), Some(Known::Home(_))))
    {
        cache.insert(name.to_owned(), answer);
    }
}

/// A `~name` prefix that names a login, not a directory-stack entry (`~2`, `~+1`, `~-1`) or a quoted or expanded word.
fn login_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(['-', '+'])
        && !name.bytes().all(|b| b.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// Every `~name` not yet known that [`expand_word`] would read: the leading `~name` of an `rm` operand the parser kept
/// as its source spelling, in an `rm` some deny or ask rule can reach; with `want_self`, [`SELF`] too when such an
/// `rm` exists. Text elsewhere (`echo '~u'`, `https://h/~u`) and a command no rule reaches look nothing up (round-3
/// R3-2).
fn tilde_user_names(policy: &CompiledPolicy, cmd: &str, want_self: bool) -> Vec<String> {
    #[cfg(test)]
    PARSES.with(|parses| parses.set(parses.get() + 1));
    let Ok(cache) = USER_HOMES.lock() else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    let mut reached = false;
    'commands: for parsed in all_commands_from_script(cmd).unwrap_or_default() {
        let (raw, spelled) = (parsed.words(), parsed.spelled());
        let inner = normalize_command_words(raw).words;
        let Some(head) = inner.first() else { continue };
        if normalized_command_head(inner).as_deref() != Some("rm")
            || rm_rules(policy, &[head.as_str(), "rm"], None, &[]).is_empty()
        {
            continue;
        }
        reached = true;
        let Some(flags) = suffix_flags(raw, spelled, inner) else {
            continue;
        };
        for (word, _) in inner
            .iter()
            .zip(flags)
            .skip(1)
            .filter(|(_, spelled)| **spelled)
        {
            let Some(after) = word.strip_prefix('~') else {
                continue;
            };
            let name = &after[..after.find('/').unwrap_or(after.len())];
            if login_name(name) && !known(&cache, name) && !names.iter().any(|n| n == name) {
                names.push(name.to_owned());
                // Past the cap the current user's own home is still looked up (round-6 Astra H3).
                if names.len() == USERS_PER_COMMAND {
                    break 'commands;
                }
            }
        }
    }
    if want_self && reached && !known(&cache, SELF) {
        names.push(SELF.to_owned());
    }
    names
}

/// Look `names` up in the user database (blocking) and remember the answers.
pub(crate) fn lookup_tilde_users(names: Vec<String>) {
    for name in names {
        lookup_tilde_user(&name);
    }
}

/// Look `name` up in the user database (blocking) and remember the answer, a miss included.
fn lookup_tilde_user(name: &str) {
    let answer = match lookup_user(name) {
        Some(home) => Known::Home(home),
        None => Known::Miss(std::time::Instant::now()),
    };
    remember(name, answer);
}

/// The home the user database gives `name` ([`SELF`]: the current user).
#[cfg(unix)]
fn lookup_user(name: &str) -> Option<String> {
    // Test seam: a user database that hangs on this name (or on the current user).
    #[cfg(test)]
    assert!(!name.starts_with("u50panic"), "u50 lookup panics");
    #[cfg(test)]
    if name.starts_with("u50hang")
        || (name == SELF && SELF_HANGS.load(std::sync::atomic::Ordering::SeqCst))
    {
        if name == "u50hangdedup" {
            DEDUP_LOOKUPS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        hang_forever();
    }
    let user = if name == SELF {
        nix::unistd::User::from_uid(nix::unistd::getuid())
    } else {
        nix::unistd::User::from_name(name)
    };
    user.ok()
        .flatten()
        .and_then(|user| user.dir.into_os_string().into_string().ok())
        .filter(|home| !home.is_empty())
}

/// No user database: only the current user's home, as the platform gives it.
#[cfg(not(unix))]
fn lookup_user(name: &str) -> Option<String> {
    (name == SELF)
        .then(fuigo_dirs::home_dir)
        .flatten()
        .and_then(|home| home.into_os_string().into_string().ok())
        .filter(|home| !home.is_empty())
}

#[cfg(all(test, unix))]
static DEDUP_LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
// Test seam: how many times this thread parsed a command for `~name` lookups.
#[cfg(test)]
thread_local! {
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
/// Serializes the tests that change the current user's cached home.
#[cfg(all(test, unix))]
static SELF_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
#[cfg(all(test, unix))]
static SELF_HANGS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The user-database lookups running now, each with a receiver that closes when its lookup ends: a request naming one
/// waits on it rather than starting another, so a hung user database holds one blocking thread per distinct name, not
/// per request (round-4 L2).
static IN_FLIGHT: std::sync::LazyLock<
    std::sync::Mutex<HashMap<String, tokio::sync::watch::Receiver<()>>>,
> = std::sync::LazyLock::new(Default::default);

/// Most time one request waits for its user-database lookups; the rest finish in the background and only a later
/// request sees them.
const USER_LOOKUP_BUDGET: std::time::Duration = std::time::Duration::from_millis(200);

/// Look up, on the blocking pool, every `~name` a Bash command's `rm` operands may expand under `policy` (and the
/// current user's home when `HOME` is unset and a rule reaches an `rm`), before the actor decides it, waiting at most
/// [`USER_LOOKUP_BUDGET`].
pub(crate) async fn prefetch_tilde_users(
    policy: Option<&CompiledPolicy>,
    access: &crate::permission::types::AccessKind,
) {
    let (Some(policy), crate::permission::types::AccessKind::Bash(cmd)) = (policy, access) else {
        return;
    };
    // An own home already known needs no parse (round-5 L2).
    let want_self = home_unset() && !USER_HOMES.lock().is_ok_and(|cache| known(&cache, SELF));
    if !want_self && !cmd.contains('~') {
        return;
    }
    prefetch_users(tilde_user_names(policy, cmd, want_self)).await;
}

/// Most user-database lookups running at once, each on a thread of its own outside the shared blocking pool, so a
/// stalled user database cannot starve other blocking work (round-5 Astra H). A name past it is not looked up and stays
/// literal for that request; the current user's own lookup always runs (at most one, see [`IN_FLIGHT`]).
const LOOKUP_THREADS_CAP: usize = 16;
static LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The current user's own lookups, counted apart so one never takes one of the [`LOOKUP_THREADS_CAP`] (round-6 Grok L).
static SELF_LOOKUPS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// The counter and cap a lookup of `name` runs under.
fn lookup_slots(name: &str) -> (&'static std::sync::atomic::AtomicUsize, usize) {
    if name == SELF {
        (&SELF_LOOKUPS, usize::MAX)
    } else {
        (&LOOKUPS, LOOKUP_THREADS_CAP)
    }
}

/// Look each of `names` up on its own lookup thread (one slow name holds no other, round-5 L3), sharing a lookup
/// already running, waiting at most [`USER_LOOKUP_BUDGET`]; a name still unanswered then is remembered as a miss, so
/// the next requests do not wait on it again for [`MISS_TTL`] (Grok round-4 M). A name no thread was free for is
/// not a miss: nothing was asked.
async fn prefetch_users(mut names: Vec<String>) {
    if let Ok(cache) = USER_HOMES.lock() {
        names.retain(|name| !known(&cache, name));
    }
    if names.is_empty() {
        return;
    }
    let mut waits = Vec::new();
    let mut fresh = Vec::new();
    {
        let Ok(mut in_flight) = IN_FLIGHT.lock() else {
            return;
        };
        for name in &names {
            if let Some(running) = in_flight.get(name) {
                waits.push(running.clone());
            } else {
                let (done, running) = tokio::sync::watch::channel(());
                in_flight.insert(name.clone(), running.clone());
                waits.push(running);
                fresh.push((name.clone(), done));
            }
        }
    }
    let mut unasked = Vec::new();
    for (name, done) in fresh {
        let (running, cap) = lookup_slots(&name);
        let job_name = name.clone();
        let thread = std::thread::Builder::new().name("rm-gate-user".to_owned());
        // Closing `done` (when the lookup ends, or here when it never starts) wakes every request waiting on the name.
        let started = spawn_slotted(running, cap, thread, move || {
            // The entry goes however the lookup ends, a panic included (round-6 L6), and before `done` closes.
            struct Entry(String);
            impl Drop for Entry {
                fn drop(&mut self) {
                    if let Ok(mut in_flight) = IN_FLIGHT.lock() {
                        in_flight.remove(&self.0);
                    }
                }
            }
            let _done = done;
            let entry = Entry(job_name);
            lookup_tilde_user(&entry.0);
        });
        if !started {
            if let Ok(mut in_flight) = IN_FLIGHT.lock() {
                in_flight.remove(&name);
            }
            unasked.push(name);
        }
    }
    #[cfg(test)]
    LOOKUP_WAITS.with(|waits| waits.set(waits.get() + 1));
    let timed_out = tokio::time::timeout(USER_LOOKUP_BUDGET, async {
        for mut running in waits {
            let _ = running.changed().await;
        }
    })
    .await
    .is_err();
    if timed_out {
        let now = std::time::Instant::now();
        for name in names.iter().filter(|name| !unasked.contains(name)) {
            remember(name, Known::Miss(now));
        }
    }
}

/// [`prefetch_tilde_users`] on this thread with no time bound, for a caller outside the actor (tests).
#[cfg(test)]
pub(crate) fn prefetch_tilde_users_blocking(policy: &CompiledPolicy, cmd: &str) {
    lookup_tilde_users(tilde_user_names(policy, cmd, home_unset()));
}

/// The value of `HOME` (`dollar_home`, see [`dollar_home`]) or `PWD` named after a `$` (`NAME` or `{NAME}`); `None`
/// for any other expansion.
fn variable<'a>(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    cwd: &'a str,
    home: Option<&'a str>,
) -> Option<&'a str> {
    let braced = chars.next_if_eq(&'{').is_some();
    let mut name = String::new();
    while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '_') {
        // No name past `HOME`'s length is one of ours: stop there, so a long name costs nothing (round-9 L).
        if name.len() == "HOME".len() {
            return None;
        }
        name.push(c);
    }
    if braced && chars.next() != Some('}') {
        return None;
    }
    match name.as_str() {
        "HOME" => home,
        "PWD" => Some(cwd),
        _ => None,
    }
}

/// One directory's names, indexed once by name and by case fold so each lookup is constant time (a scan per operand
/// was quadratic when one `rm` names thousands of a directory's links).
struct DirIndex {
    exact: HashSet<OsString>,
    folded: HashMap<String, Vec<OsString>>,
}

/// A name case-folded (ASCII and simple Unicode lower-casing), the key a differently-cased name is looked up under.
fn fold(name: &OsStr) -> String {
    name.to_string_lossy()
        .chars()
        .flat_map(char::to_lowercase)
        .collect()
}

impl DirIndex {
    fn new(entries: impl IntoIterator<Item = OsString>) -> Self {
        let mut index = Self {
            exact: HashSet::new(),
            folded: HashMap::new(),
        };
        for name in entries {
            index
                .folded
                .entry(fold(&name))
                .or_default()
                .push(name.clone());
            index.exact.insert(name);
        }
        index
    }

    /// The entry `name` names: itself when listed, else the listed entry that folds to the same name and is the same
    /// file (`id` gives an entry's identity). Only those few candidates are identified, each identity dropped at once,
    /// so no lookup touches the whole directory or holds a handle (round-3 L1, M3); the volume still decides which
    /// entry a differently-cased name opens, so of two hard-linked entries only the one that folds to `name` is taken.
    /// When `name` itself cannot be identified, every entry that folds to it (each one more escalation form, round-3
    /// R3-6); empty when none does.
    fn leaf<K: PartialEq>(&self, name: &OsStr, id: impl Fn(&OsStr) -> Option<K>) -> Vec<OsString> {
        if self.exact.contains(name) {
            return vec![name.to_os_string()];
        }
        let Some(candidates) = self.folded.get(&fold(name)) else {
            return Vec::new();
        };
        let Some(wanted) = id(name) else {
            return candidates.clone();
        };
        candidates
            .iter()
            .find(|entry| id(entry).is_some_and(|key| key == wanted))
            .cloned()
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod expand_tests {
    use super::{DirIndex, OperandFs, expand_word, operand, rule_dir, suffix_flags};
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    /// A case-insensitive volume holding `/w/Secret` (a file) and `/w/Link` (a symlink), with nothing touched on disk.
    struct FoldingFs;
    impl FoldingFs {
        const ENTRIES: [(&str, bool); 2] = [("Secret", false), ("Link", true)];
        fn find(path: &Path) -> Option<(&'static str, bool)> {
            let name = path.strip_prefix("/w").ok()?.to_str()?;
            Self::ENTRIES
                .into_iter()
                .find(|(entry, _)| entry.eq_ignore_ascii_case(name))
        }
    }
    impl OperandFs for FoldingFs {
        fn entry(&mut self, path: &Path) -> Option<bool> {
            Self::find(path).map(|(_, link)| link)
        }
        fn resolve(&mut self, path: &Path) -> Option<PathBuf> {
            if path == Path::new("/w") {
                return Some(path.to_path_buf());
            }
            match Self::find(path)? {
                (_, true) => Some(PathBuf::from("/elsewhere/target")),
                (name, false) => Some(Path::new("/w").join(name)),
            }
        }
        fn leaf_case(&mut self, dir: &Path, name: &OsStr) -> Vec<OsString> {
            vec![
                Self::find(&dir.join(name))
                    .map_or_else(|| name.to_os_string(), |(entry, _)| entry.into()),
            ]
        }
    }

    #[test]
    fn an_operand_takes_its_on_disk_case_on_a_folding_volume() {
        let roots = [PathBuf::from("/w")];
        let spellings =
            |word: &str| operand(1, word, None, Path::new("/w"), &roots, None, &mut FoldingFs).all;
        // A file: the whole path resolved (on-disk case).
        assert!(
            spellings("SECRET").contains(&"Secret".to_owned()),
            "{:?}",
            spellings("SECRET")
        );
        assert!(spellings("./secret").contains(&"Secret".to_owned()));
        // A link: its own name in on-disk case, the link not followed.
        let link = spellings("LINK");
        assert!(link.contains(&"Link".to_owned()), "{link:?}");
        assert!(!link.iter().any(|s| s.contains("target")), "{link:?}");
    }

    /// Round-4 M2: a leading-wildcard rule sees an operand's on-disk case (an escalation-only new form), and only an
    /// in-cwd operand's absolute spelling is held back below a rule naming the cwd.
    #[test]
    fn a_leading_wildcard_rule_sees_the_on_disk_case() {
        use super::{Form, rm_rules};
        use crate::permission::policy::CompiledPolicy;
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let roots = [PathBuf::from("/w")];
        let spelled = operand(
            1,
            "SECRET",
            None,
            Path::new("/w"),
            &roots,
            None,
            &mut FoldingFs,
        );
        assert!(
            spelled.all.iter().any(|s| s == "Secret"),
            "{:?}",
            spelled.all
        );
        let policy = CompiledPolicy::new(PermissionConfig::new(vec![
            parse_permission_rule("Bash(rm *ret)", RuleAction::Deny).unwrap(),
            parse_permission_rule("Bash(rm -rf /w)", RuleAction::Deny).unwrap(),
        ]));
        let rules = rm_rules(&policy, &["rm"], None, &roots);
        assert!(!rules[0].matches("rm SECRET", Form::New, &mut |_| true));
        assert!(rules[0].matches("rm Secret", Form::New, &mut |_| true));
        assert!(rules[1].matches("rm -rf /w/build", Form::New, &mut |_| true));
        assert!(!rules[1].matches("rm -rf /w/build", Form::InCwdAbsolute, &mut |_| true));
    }

    /// Review F: the combination whose bytes cross the cap is still checked.
    #[test]
    fn the_combination_that_crosses_the_byte_cap_is_checked() {
        use super::{COMBO_BYTES_CAP, FORM_CAP, Operand, Verdict, check_combinations, rm_rules};
        use crate::permission::policy::CompiledPolicy;
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let policy = CompiledPolicy::new(PermissionConfig::new(vec![
            parse_permission_rule("Bash(rm secret*)", RuleAction::Deny).unwrap(),
        ]));
        let rules = rm_rules(&policy, &["rm"], None, &[]);
        let words = vec!["rm".to_owned(), "x".to_owned()];
        // Each combination is under the form cap; the last one takes them over the byte cap.
        let pad = "p".repeat(FORM_CAP - 100);
        let all: Vec<String> = std::iter::once("x".to_owned())
            .chain((0..COMBO_BYTES_CAP / FORM_CAP).map(|n| format!("p{n} {pad}")))
            .chain([format!("secret {pad}")])
            .collect();
        let operands = [Operand {
            index: 1,
            expanded: false,
            all,
            written_in_cwd: false,
            in_cwd: Vec::new(),
        }];
        let mut verdict = Verdict {
            ask: false,
            rc: std::collections::HashSet::new(),
            seen: std::collections::HashSet::new(),
            allowance: None,
        };
        assert!(matches!(
            check_combinations(&words, &operands, &rules, &mut verdict),
            Some(crate::permission::policy::GateDecision::Reject(_))
        ));
    }

    #[test]
    fn peeled_flags_only_for_a_true_suffix() {
        let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        let raw = words(&["sudo", "rm", "$HOME/x"]);
        let spelled = [false, false, true];
        assert_eq!(
            suffix_flags(&raw, &spelled, &raw[1..]),
            Some(&[false, true][..])
        );
        // Same length, not a suffix: nothing is a source spelling.
        assert_eq!(suffix_flags(&raw, &spelled, &words(&["rm", "other"])), None);
        assert_eq!(suffix_flags(&raw, &spelled[..2], &raw[1..]), None);
    }

    #[test]
    fn a_rule_after_multibyte_whitespace_does_not_panic() {
        for pattern in [
            "rm\u{a0}secret*",
            "rm\u{3000}/proj/secret*",
            "rm \u{3000}x/y",
            "\u{2003}",
        ] {
            let _ = rule_dir(pattern, None);
        }
        assert!(rule_dir("rm\u{3000}/proj/secret*", None).is_some());
    }

    /// Round 3 #7: a link's on-disk name is the listed entry that folds to the written name and is the same file, so
    /// the volume confirms the pairing. Simple folding never pairs `ß` with `SS` (nor do NTFS's or APFS's).
    #[test]
    fn a_leaf_takes_its_on_disk_case_from_the_entry_that_is_the_same_file() {
        let listed = ["secret", "Other", "Ünï", "straße"];
        // What the volume resolves each name to: one identity per file.
        let id = |name: &OsStr| -> Option<(u64, u64)> {
            match name.to_str()? {
                "secret" | "SECRET" => Some((1, 1)),
                "Other" | "other" => Some((1, 2)),
                "Ünï" | "üNÏ" => Some((1, 3)),
                "straße" | "STRASSE" => Some((1, 4)),
                _ => None,
            }
        };
        let index = DirIndex::new(listed.map(OsString::from));
        let leaf = |name: &str| index.leaf(OsStr::new(name), id);
        assert_eq!(leaf("SECRET"), ["secret"]);
        assert_eq!(leaf("secret"), ["secret"]);
        assert_eq!(leaf("other"), ["Other"]);
        assert_eq!(leaf("üNÏ"), ["Ünï"]);
        assert!(leaf("STRASSE").is_empty());
        assert!(leaf("missing").is_empty());
        // Both spellings listed (a case-sensitive volume): each names itself.
        let both = DirIndex::new(["Secret", "SECRET"].map(OsString::from));
        assert_eq!(
            both.leaf(OsStr::new("SECRET"), |_| None::<(u64, u64)>),
            ["SECRET"]
        );
    }

    /// Round-3 R3-3: hard-linked symlinks `Safe` and `Secret` share one identity; `SECRET` is the entry that folds to
    /// it, never `Safe`.
    #[test]
    fn hard_linked_entries_respell_by_fold_not_by_identity() {
        let index = DirIndex::new(["Safe", "Secret"].map(OsString::from));
        assert_eq!(index.leaf(OsStr::new("SECRET"), |_| Some(7u64)), ["Secret"]);
        assert_eq!(index.leaf(OsStr::new("SAFE"), |_| Some(7u64)), ["Safe"]);
    }

    /// Round-3 R3-6: when the written name cannot be identified, every entry that folds to it is a form, so a
    /// case-only deny still matches.
    #[test]
    fn an_unidentified_leaf_takes_every_fold_candidate() {
        let index = DirIndex::new(["Secret", "SECRET", "other"].map(OsString::from));
        let mut leaves = index.leaf(OsStr::new("secret"), |_| None::<u64>);
        leaves.sort();
        assert_eq!(leaves, ["SECRET", "Secret"]);
    }
    use std::path::Path;

    #[test]
    fn source_words_expand_only_where_bash_expands_them() {
        let cwd = Path::new("/w/proj");
        let home = Some(Path::new("/h/me"));
        let expand = |s: &str| expand_word(s, cwd, home, Some("/h/me"));
        assert_eq!(expand("~/x").as_deref(), Some("/h/me/x"));
        assert_eq!(expand("~").as_deref(), Some("/h/me"));
        assert_eq!(expand("~+/x").as_deref(), Some("/w/proj/x"));
        assert_eq!(expand("$PWD/x").as_deref(), Some("/w/proj/x"));
        assert_eq!(expand("${PWD}/x").as_deref(), Some("/w/proj/x"));
        assert_eq!(expand("\"$PWD/x\"").as_deref(), Some("/w/proj/x"));
        assert_eq!(expand("\"\"$PWD/x").as_deref(), Some("/w/proj/x"));
        assert_eq!(expand("$HOME/x").as_deref(), Some("/h/me/x"));
        assert_eq!(expand("\"${HOME}\"/x").as_deref(), Some("/h/me/x"));
        // Quoted: literal text, no expansion.
        assert_eq!(expand("'$PWD'/x").as_deref(), Some("$PWD/x"));
        assert_eq!(expand("\\$PWD/x").as_deref(), Some("$PWD/x"));
        assert_eq!(expand("\"~\"/x").as_deref(), Some("~/x"));
        assert_eq!(expand("''~/x").as_deref(), Some("~/x"));
        // Not pinned.
        for word in [
            "$PWDX/x",
            "$OTHER/x",
            "~user/x",
            "$(pwd)/x",
            "`pwd`/x",
            "$PWD/*",
            "${PWD:-/}/x",
            "$1",
        ] {
            assert_eq!(expand(word), None, "{word}");
        }
        // An unquoted value that splits is not pinned; quoted it is.
        let spaced = Path::new("/w/my proj");
        assert_eq!(expand_word("$PWD/x", spaced, home, None), None);
        assert_eq!(
            expand_word("\"$PWD/x\"", spaced, home, None).as_deref(),
            Some("/w/my proj/x")
        );
        assert_eq!(expand_word("~/x", cwd, None, None), None);
    }

    /// Round 3 #8, round-3 L2: `~-` stays literal (the tool shell's `OLDPWD` is not known here, and Fuigo's own is not
    /// it); it and the directory-stack forms are never looked up as a user, and a `~name` nobody prefetched stays
    /// literal (the decision never asks the user database).
    #[test]
    fn tilde_minus_stays_literal_and_never_a_user() {
        use super::{expand_word, login_name, tilde_user_names};
        let cwd = Path::new("/w/proj");
        assert_eq!(
            expand_word("~-/x", cwd, None, None).as_deref(),
            Some("~-/x")
        );
        assert_eq!(expand_word("~-", cwd, None, None).as_deref(), Some("~-"));
        for name in ["-", "+", "-1", "+2", "3", ""] {
            assert!(!login_name(name), "{name}");
        }
        assert!(login_name("root") && login_name("a-b.c_d"));
        assert_eq!(
            tilde_user_names(
                &rm_deny(),
                "rm ~-/x ~+/y ~2/z a~b/c ~nobody_u50x/d ~nobody_u50x/e",
                false
            ),
            vec!["nobody_u50x".to_owned()]
        );
        assert_eq!(expand_word("~nobody_u50y/x", cwd, None, None), None);
    }

    /// Round-3 L3 and Grok round-4 M: a `~name` the user database does not know is remembered as a miss for
    /// [`super::MISS_TTL`] (no lookup per request), then looked up again, so a user created later is seen.
    #[cfg(unix)]
    #[test]
    fn a_tilde_user_miss_is_cached_for_a_short_ttl() {
        use super::{Known, MISS_TTL, USER_HOMES, lookup_tilde_users, tilde_user_names};
        lookup_tilde_users(vec!["nobody_u50_miss".to_owned()]);
        assert!(matches!(
            USER_HOMES.lock().unwrap().get("nobody_u50_miss"),
            Some(Known::Miss(_))
        ));
        assert!(tilde_user_names(&rm_deny(), "rm ~nobody_u50_miss/x", false).is_empty());
        // Past the TTL it is a name to look up again (an instant that old exists only on a host up that long).
        let Some(old) = std::time::Instant::now().checked_sub(MISS_TTL * 2) else {
            eprintln!("skipped: the host has been up for less than twice the TTL");
            return;
        };
        USER_HOMES
            .lock()
            .unwrap()
            .insert("nobody_u50_miss".to_owned(), Known::Miss(old));
        assert_eq!(
            tilde_user_names(&rm_deny(), "rm ~nobody_u50_miss/x", false),
            vec!["nobody_u50_miss".to_owned()]
        );
    }

    /// Grok round-4 M: a `~name` lookup that times out is remembered as a miss, so the next request does not wait the
    /// budget on it again: the lookup never ends, the first request waits on it once, the second not at all.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_timed_out_user_lookup_is_not_waited_on_again() {
        use crate::permission::types::AccessKind;
        let deny = rm_deny();
        let cmd = AccessKind::Bash("rm ~u50hangttl/secret".to_owned());
        super::LOOKUP_WAITS.with(|waits| waits.set(0));
        let started = std::time::Instant::now();
        super::prefetch_tilde_users(Some(&deny), &cmd).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        assert_eq!(super::LOOKUP_WAITS.with(std::cell::Cell::get), 1);
        super::prefetch_tilde_users(Some(&deny), &cmd).await;
        assert_eq!(super::LOOKUP_WAITS.with(std::cell::Cell::get), 1);
        assert!(super::IN_FLIGHT.lock().unwrap().contains_key("u50hangttl"));
    }

    /// Grok round-4 H: with `HOME` unset the current user's home comes from the user database off the caller, bounded
    /// like `~name`; a database that hangs leaves `~` literal and returns well inside the hang.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hanging_home_lookup_is_bounded() {
        use std::sync::atomic::Ordering;
        let _serial = super::SELF_TESTS.lock().await;
        super::TEST_HOME.with(|home| *home.borrow_mut() = Some(None));
        super::USER_HOMES.lock().unwrap().remove(super::SELF);
        super::SELF_HANGS.store(true, Ordering::SeqCst);
        let started = std::time::Instant::now();
        let home = super::tilde_home_bounded().await;
        let waited = started.elapsed();
        super::SELF_HANGS.store(false, Ordering::SeqCst);
        super::TEST_HOME.with(|home| *home.borrow_mut() = None);
        // The lookup never ends: the caller returned while it still runs.
        assert!(waited < std::time::Duration::from_secs(10), "{waited:?}");
        assert_eq!(home, None);
        assert!(super::IN_FLIGHT.lock().unwrap().contains_key(super::SELF));
    }

    /// Astra round-4 H3: `$HOME` is the variable alone (unset: empty, so `"$HOME/secret"` is `/secret`); only `~`
    /// takes the user database's home.
    #[test]
    fn dollar_home_never_takes_the_user_database_home() {
        let cwd = Path::new("/work");
        let passwd = Some(Path::new("/home/u"));
        let unset = super::dollar_home_from(None);
        assert_eq!(unset.as_deref(), Some(""));
        for word in ["\"$HOME/secret\"", "$HOME/secret", "${HOME}/secret"] {
            assert_eq!(
                expand_word(word, cwd, passwd, unset.as_deref()).as_deref(),
                Some("/secret"),
                "{word}"
            );
        }
        assert_eq!(
            expand_word("~/secret", cwd, passwd, unset.as_deref()).as_deref(),
            Some("/home/u/secret")
        );
        // Nothing left: no operand.
        assert_eq!(expand_word("$HOME", cwd, passwd, unset.as_deref()), None);
    }

    fn rm_deny() -> crate::permission::policy::CompiledPolicy {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![
            parse_permission_rule("Bash(rm secret*)", RuleAction::Deny).unwrap(),
        ]))
    }

    /// Round-3 R3-2: only a source-spelled `rm` operand under a reachable deny or ask rule names a user to look up;
    /// prose, URLs, quoted words, other commands and a policy with no rm rule look nothing up.
    #[test]
    fn only_rm_operands_under_an_rm_rule_name_users() {
        use super::tilde_user_names;
        let deny = rm_deny();
        for cmd in [
            "echo '~u50echo'",
            "echo ~u50echo/x",
            "curl https://host/~u50url",
            "rm '~u50quoted/x'",
            "rm a~u50inner/x",
        ] {
            assert!(tilde_user_names(&deny, cmd, false).is_empty(), "{cmd}");
        }
        assert_eq!(
            tilde_user_names(&deny, "echo hi && rm -f ~u50op/x", false),
            vec!["u50op".to_owned()]
        );
        let unrelated = crate::permission::policy::CompiledPolicy::new(
            crate::permission::types::PermissionConfig::new(vec![
                crate::permission::rules::parse_permission_rule(
                    "Bash(git push*)",
                    crate::permission::types::RuleAction::Deny,
                )
                .unwrap(),
            ]),
        );
        assert!(tilde_user_names(&unrelated, "rm ~u50op/x", false).is_empty());
    }

    /// Round-3 R3-2: a user database that hangs holds the request for at most the budget; the name stays literal and
    /// the decision proceeds.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hanging_user_lookup_is_bounded() {
        use crate::permission::types::AccessKind;
        let deny = rm_deny();
        let cmd = "rm ~u50hang/secret".to_owned();
        let started = std::time::Instant::now();
        super::prefetch_tilde_users(Some(&deny), &AccessKind::Bash(cmd)).await;
        let waited = started.elapsed();
        // The lookup never ends: the request returned while it still runs.
        assert!(waited < std::time::Duration::from_secs(10), "{waited:?}");
        assert!(super::IN_FLIGHT.lock().unwrap().contains_key("u50hang"));
        assert_eq!(
            expand_word("~u50hang/secret", Path::new("/w"), None, None),
            None
        );
    }

    /// Round-4 L2: requests naming a `~name` whose lookup still hangs wait on that lookup instead of starting another:
    /// N requests, one lookup (one blocking thread held).
    #[cfg(unix)]
    #[tokio::test]
    async fn requests_share_one_hanging_user_lookup() {
        use crate::permission::types::AccessKind;
        use std::sync::atomic::Ordering;
        let deny = rm_deny();
        // Each request returns after the budget while the lookup still hangs (3 s), so all five overlap it.
        for _ in 0..5 {
            let cmd = AccessKind::Bash("rm ~u50hangdedup/secret".to_owned());
            super::prefetch_tilde_users(Some(&deny), &cmd).await;
        }
        assert_eq!(super::DEDUP_LOOKUPS.load(Ordering::SeqCst), 1);
    }

    /// Round-5 L2: with `HOME` unset, a request parses its command for lookups only while the current user's home is
    /// not known yet; once it is, a command with no `~` is not parsed again.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_known_own_home_skips_the_parse() {
        use crate::permission::types::AccessKind;
        let _serial = super::SELF_TESTS.lock().await;
        let deny = rm_deny();
        let cmd = AccessKind::Bash("rm -f secret".to_owned());
        super::TEST_HOME.with(|home| *home.borrow_mut() = Some(None));
        super::USER_HOMES.lock().unwrap().remove(super::SELF);
        super::PARSES.with(|parses| parses.set(0));
        super::prefetch_tilde_users(Some(&deny), &cmd).await;
        let unknown = super::PARSES.with(std::cell::Cell::get);
        super::USER_HOMES.lock().unwrap().insert(
            super::SELF.to_owned(),
            super::Known::Home("/home/u50known".to_owned()),
        );
        super::prefetch_tilde_users(Some(&deny), &cmd).await;
        let known = super::PARSES.with(std::cell::Cell::get);
        super::USER_HOMES.lock().unwrap().remove(super::SELF);
        super::TEST_HOME.with(|home| *home.borrow_mut() = None);
        assert_eq!((unknown, known), (1, 1));
    }

    /// Round-5 L3, Grok M: each name is looked up on its own: a request naming a name that hangs and one that answers
    /// still learns the second inside its budget.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_hanging_name_does_not_hold_the_others() {
        // Not `root`: another test expands `~root` meanwhile.
        super::USER_HOMES.lock().unwrap().remove("daemon");
        let started = std::time::Instant::now();
        super::prefetch_users(vec!["u50hangl3".to_owned(), "daemon".to_owned()]).await;
        let waited = started.elapsed();
        // The first lookup never ends; the request returned anyway, and the second lookup answers (on a loaded host
        // perhaps after the request's budget) while the first still runs.
        assert!(waited < std::time::Duration::from_secs(10), "{waited:?}");
        while super::user_home_dir("daemon").is_none() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(30),
                "daemon unanswered"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(super::IN_FLIGHT.lock().unwrap().contains_key("u50hangl3"));
    }

    /// Round-6 Astra H3: with `HOME` unset, a command naming more unknown users than the per-command cap still looks
    /// up the current user's own home.
    #[cfg(unix)]
    #[test]
    fn the_own_home_is_looked_up_past_the_name_cap() {
        let _serial = super::SELF_TESTS.blocking_lock();
        super::TEST_HOME.with(|home| *home.borrow_mut() = Some(None));
        super::USER_HOMES.lock().unwrap().remove(super::SELF);
        let users: Vec<String> = (0..super::USERS_PER_COMMAND)
            .map(|n| format!("~u50h3u{n:02}"))
            .collect();
        let cmd = format!("rm -f {} ~/secret", users.join(" "));
        let names = super::tilde_user_names(&rm_deny(), &cmd, super::home_unset());
        super::TEST_HOME.with(|home| *home.borrow_mut() = None);
        assert_eq!(names.len(), super::USERS_PER_COMMAND + 1);
        assert!(names.iter().any(|name| name == super::SELF));
    }

    /// Round-6 Grok L: the current user's own lookup is counted apart, never in the capped shared table.
    #[test]
    fn the_own_lookup_takes_no_shared_slot() {
        let (running, cap) = super::lookup_slots(super::SELF);
        assert!(!std::ptr::eq(running, &super::LOOKUPS));
        assert_eq!(cap, usize::MAX);
        let (running, cap) = super::lookup_slots("u50other");
        assert!(std::ptr::eq(running, &super::LOOKUPS));
        assert_eq!(cap, super::LOOKUP_THREADS_CAP);
    }

    /// Round-6 L6: a lookup that panics still leaves the in-flight table, so a later request looks the name up again
    /// rather than waiting on a lookup that is gone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_panicking_user_lookup_leaves_the_in_flight_table() {
        super::prefetch_users(vec!["u50panicl6".to_owned()]).await;
        let started = std::time::Instant::now();
        while super::IN_FLIGHT.lock().unwrap().contains_key("u50panicl6") {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "the entry stays"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Round-5 Astra H: lookups run on their own threads, never the shared blocking pool, so names whose lookups hang
    /// leave `spawn_blocking` free (here a pool of two threads, four hung names).
    #[cfg(unix)]
    #[test]
    fn hung_user_lookups_do_not_starve_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(2)
            .build()
            .unwrap();
        runtime.block_on(async {
            let names = (0..4).map(|n| format!("u50hangpool{n}")).collect();
            super::prefetch_users(names).await;
            let started = std::time::Instant::now();
            let answer = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                tokio::task::spawn_blocking(|| 7),
            )
            .await;
            assert!(matches!(answer, Ok(Ok(7))), "{:?}", started.elapsed());
        });
    }

    /// Round-5 Astra M: a full cache drops its expired misses, so a new name is still remembered.
    #[test]
    fn a_full_cache_evicts_expired_misses() {
        // An instant that old exists only on a host up that long (round-6 L10).
        let Some(old) = std::time::Instant::now().checked_sub(super::MISS_TTL * 2) else {
            eprintln!("skipped: the host has been up for less than twice the TTL");
            return;
        };
        {
            let mut cache = super::USER_HOMES.lock().unwrap();
            let mut n = 0;
            while cache.len() < super::USER_HOMES_CAP {
                cache.insert(format!("u50evict{n}"), super::Known::Miss(old));
                n += 1;
            }
        }
        super::remember(
            "u50evictnew",
            super::Known::Home("/home/u50evictnew".to_owned()),
        );
        let mut cache = super::USER_HOMES.lock().unwrap();
        assert!(matches!(
            cache.get("u50evictnew"),
            Some(super::Known::Home(_))
        ));
        assert!(!cache.contains_key("u50evict0"));
        cache.remove("u50evictnew");
    }

    /// Round-3 L1, M3: a differently-cased name identifies only the entries that fold to it, never the whole directory,
    /// and keeps no identity (on Windows, a handle) once the lookup returns.
    #[test]
    fn a_leaf_lookup_identifies_only_case_fold_candidates() {
        let mut listed: Vec<OsString> = (0..10_000).map(|n| format!("f{n}").into()).collect();
        listed.push("Secret".into());
        let index = DirIndex::new(listed);
        let calls = std::cell::Cell::new(0);
        let id = |name: &OsStr| {
            calls.set(calls.get() + 1);
            name.to_str()
                .filter(|name| name.eq_ignore_ascii_case("secret"))
                .map(|_| 7u64)
        };
        assert_eq!(index.leaf(OsStr::new("SECRET"), id), ["Secret"]);
        assert_eq!(
            calls.get(),
            2,
            "the written name and its one fold candidate"
        );
        calls.set(0);
        assert!(index.leaf(OsStr::new("OTHER"), id).is_empty());
        assert_eq!(
            calls.get(),
            0,
            "no candidate folds to it: nothing is identified"
        );
    }
}

#[cfg(test)]
mod budget_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    use super::{FS_JOBS_CAP, run_job};

    fn thread() -> std::thread::Builder {
        std::thread::Builder::new()
    }

    /// Round-5 L1: past [`FS_JOBS_CAP`] running jobs no job starts and no slot is taken; below it a job runs and gives
    /// its slot back.
    #[test]
    fn a_full_job_table_starts_nothing() {
        static RUNNING: AtomicUsize = AtomicUsize::new(FS_JOBS_CAP);
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&ran);
        let answer = run_job(&RUNNING, thread(), Duration::from_secs(60), move || {
            flag.store(true, Ordering::SeqCst);
        });
        assert_eq!(answer, Err(RecvTimeoutError::Disconnected));
        assert!(!ran.load(Ordering::SeqCst));
        assert_eq!(RUNNING.load(Ordering::SeqCst), FS_JOBS_CAP);
        RUNNING.store(FS_JOBS_CAP - 1, Ordering::SeqCst);
        assert_eq!(
            run_job(&RUNNING, thread(), Duration::from_secs(60), || 7),
            Ok(7)
        );
        settles(&RUNNING, FS_JOBS_CAP - 1);
    }

    /// Round-5 L1: a job that panics, and a thread that cannot be spawned, give the slot back.
    #[test]
    fn a_panic_or_a_failed_spawn_frees_the_slot() {
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        let panicked = run_job(&RUNNING, thread(), Duration::from_secs(60), || -> u8 {
            panic!("u50 job panics")
        });
        assert_eq!(panicked, Err(RecvTimeoutError::Disconnected));
        settles(&RUNNING, 0);
        // No address space holds a 1 PiB stack: the spawn fails.
        let unspawnable = thread().stack_size(1 << 50);
        let failed = run_job(&RUNNING, unspawnable, Duration::from_secs(60), || 7);
        assert_eq!(failed, Err(RecvTimeoutError::Disconnected));
        assert_eq!(RUNNING.load(Ordering::SeqCst), 0);
    }

    /// The count `running` reaches once the job thread has unwound.
    fn settles(running: &AtomicUsize, count: usize) {
        let started = std::time::Instant::now();
        while running.load(Ordering::SeqCst) != count {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "stuck at {running:?}"
            );
            std::thread::yield_now();
        }
    }

    /// Round-5 L6: one decision does at most [`super::NEW_FORM_CHECKS_CAP`] new-form matching, so an `rm` of 10k
    /// distinct operands under 400 rules (some 80 MB of matching uncapped) returns fast; the 1.0.50 forms still bind.
    #[test]
    fn a_huge_distinct_operand_rm_is_capped() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let dir = tempfile::tempdir().unwrap();
        let rules = (0..400)
            .map(|k| {
                parse_permission_rule(&format!("Bash(rm *u50k{k}*)"), RuleAction::Deny).unwrap()
            })
            .collect();
        let policy = crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(rules));
        let words: Vec<String> = ["rm", "-f"]
            .into_iter()
            .map(str::to_owned)
            .chain((0..10_000).map(|i| format!("f{i}")))
            .collect();
        // The filesystem facts of many operands take long on a loaded host: no timeout here.
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        let scope = super::decision_scope();
        let started = std::time::Instant::now();
        let decided = super::rm_operand_gate(&policy, &words, None, dir.path(), &[]);
        let took = started.elapsed();
        let spent = spent();
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        eprintln!("u50-rm2 10k distinct operands x 400 rules: {took:?}, {spent} bytes");
        assert!(decided.is_none());
        assert!(spent > super::NEW_FORM_CHECKS_CAP / 2, "{spent}");
        assert!(spent <= super::NEW_FORM_CHECKS_CAP, "{spent}");
        assert!(took < Duration::from_secs(120), "{took:?}");
    }

    /// The new-form work the open decision has charged.
    fn spent() -> usize {
        super::DECISION
            .with(std::cell::Cell::get)
            .map_or(0, |bounds| bounds.spent)
    }

    /// Round-7: the decision's new-form work is a hard ceiling with no per-operand floor, so 200k distinct operands
    /// under 400 rules charge at most [`super::NEW_FORM_CHECKS_CAP`] (a 4 KiB floor alone would be 800 MB).
    #[test]
    fn two_hundred_thousand_operands_stay_under_the_ceiling() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let dir = tempfile::tempdir().unwrap();
        let rules = (0..400)
            .map(|k| {
                parse_permission_rule(&format!("Bash(rm *u50k{k}*)"), RuleAction::Deny).unwrap()
            })
            .collect();
        let policy = crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(rules));
        let words: Vec<String> = ["rm", "-f"]
            .into_iter()
            .map(str::to_owned)
            .chain((0..200_000).map(|i| format!("f{i}")))
            .collect();
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        super::FORMS_BUILT.with(|built| built.set(0));
        super::TICKS.with(|ticks| ticks.set(0));
        let scope = super::decision_scope();
        let started = std::time::Instant::now();
        let decided = super::rm_operand_gate(&policy, &words, None, dir.path(), &[]);
        let took = started.elapsed();
        let spent = spent();
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        let built = super::FORMS_BUILT.with(std::cell::Cell::get);
        let ticks = super::TICKS.with(std::cell::Cell::get);
        eprintln!(
            "u50-rm2 200k distinct operands x 400 rules: {took:?}, {spent} bytes, {built} forms, {ticks} iterations"
        );
        assert!(decided.is_none());
        assert!(spent <= super::NEW_FORM_CHECKS_CAP, "{spent}");
        // Every form built is charged at least its own bytes, so no more forms than the ceiling allows.
        assert!(
            built <= super::NEW_FORM_CHECKS_CAP / "rm f0".len(),
            "{built}"
        );
        // Round-7 M1, time-independent: every loop iteration is charged at least one unit (a form's bytes, or a word of
        // a rank walk, round-8), save a constant few per operand (one failed spend per loop); walking the 400 directory-less rules per in-cwd path and lead
        // uncharged was some 160 million.
        assert!(ticks <= spent + 16 * 200_000, "{ticks}");
    }

    /// Round-7 Astra H (backstop A, item B): a 2 KiB `HOME` outside the cwd and 20,000 `~/x` operands charge each form
    /// its expanded bytes before it is built and build none over [`super::FORM_CAP`] (some 40 MB a rank form before).
    #[test]
    fn long_expanded_spellings_are_charged_and_capped() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let dir = tempfile::tempdir().unwrap();
        let rule = parse_permission_rule("Bash(rm /u50none/*)", RuleAction::Deny).unwrap();
        let policy =
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![rule]));
        let home = format!("/{}", vec!["h".repeat(203); 10].join("/"));
        assert!(home.len() >= 2_000);
        let words: Vec<String> = std::iter::once("rm".to_owned())
            .chain(std::iter::repeat_n("~/x".to_owned(), 20_000))
            .collect();
        let spelled: Vec<bool> = std::iter::once(false)
            .chain(std::iter::repeat_n(true, 20_000))
            .collect();
        super::TEST_HOME.with(|var| *var.borrow_mut() = Some(Some(home.into())));
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        super::FORM_BYTES_MAX.with(|max| max.set(0));
        super::FORM_BYTES_TOTAL.with(|total| total.set(0));
        let scope = super::decision_scope();
        let started = std::time::Instant::now();
        let decided = super::rm_operand_gate(&policy, &words, Some(&spelled), dir.path(), &[]);
        let took = started.elapsed();
        let spent = spent();
        // The new-form time used (the filesystem wait not counted).
        let used = super::new_form_time()
            - super::DECISION
                .with(std::cell::Cell::get)
                .map_or(Duration::ZERO, |bounds| bounds.time_left);
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        super::TEST_HOME.with(|var| *var.borrow_mut() = None);
        let longest = super::FORM_BYTES_MAX.with(std::cell::Cell::get);
        let total = super::FORM_BYTES_TOTAL.with(std::cell::Cell::get);
        eprintln!(
            "u50-rm2 20k ~/x under a 2 KiB HOME: {took:?} ({used:?} new-form), {spent} charged, {total} built, \
             longest {longest}"
        );
        assert!(decided.is_none());
        // The time itself is the backstop's to bound (250 ms outside tests): a loaded host stretches any measure of it.
        assert!(longest <= super::FORM_CAP, "{longest}");
        // Every byte built was charged first.
        assert!(total <= spent, "{total} built, {spent} charged");
        assert!(spent <= super::NEW_FORM_CHECKS_CAP, "{spent}");
    }

    /// Round-7 backstop A: once the decision's new-form time is out (an injected clock skew, read after
    /// [`super::CLOCK_EVERY`] iterations) no more new-form work runs and nothing escalates, here a deny the new forms
    /// would find; the rest of the decision, a later `rm` segment included, stays out of time.
    #[test]
    fn the_backstop_stops_new_form_work_when_time_is_out() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let dir = tempfile::tempdir().unwrap();
        let rules = std::iter::once("Bash(rm -rf secret)".to_owned())
            .chain((0..15).map(|k| format!("Bash(rm -rf u50pad{k}*)")))
            .map(|rule| parse_permission_rule(&rule, RuleAction::Deny).unwrap())
            .collect();
        let policy = crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(rules));
        let words: Vec<String> = ["rm", "-rf"]
            .into_iter()
            .map(str::to_owned)
            .chain((0..2_000).map(|i| format!("p{i}")))
            .chain(["secret".to_owned()])
            .collect();
        let gate = || super::rm_operand_gate(&policy, &words, None, dir.path(), &[]);
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        assert!(matches!(gate(), Some(super::GateDecision::Reject(_))));
        super::FORMS_BUILT.with(|built| built.set(0));
        let scope = super::decision_scope();
        super::TEST_CLOCK_SKEW.with(|skew| skew.set(Duration::from_secs(2 * 3600)));
        let tripped = gate();
        super::TEST_CLOCK_SKEW.with(|skew| skew.set(Duration::ZERO));
        let built = super::FORMS_BUILT.with(std::cell::Cell::get);
        let again = gate();
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        assert_eq!(tripped, None);
        assert!(built <= super::CLOCK_EVERY, "{built}");
        assert_eq!(again, None, "the decision stays out of time");
    }

    /// Round-8 Astra H2: once the decision's clock has tripped, every later `rm` segment returns at once, before the
    /// rule scan: 1,000 more segments under 400 rules take a constant few loop iterations each and no filesystem job.
    #[test]
    fn after_the_backstop_trips_later_segments_do_constant_work() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let dir = tempfile::tempdir().unwrap();
        let rules = (0..400)
            .map(|k| {
                parse_permission_rule(&format!("Bash(rm *u50k{k}*)"), RuleAction::Deny).unwrap()
            })
            .collect();
        let policy = crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(rules));
        let words: Vec<String> = ["rm", "-rf", "a", "b"].map(str::to_owned).into();
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        let scope = super::decision_scope();
        super::TEST_CLOCK_SKEW.with(|skew| skew.set(Duration::from_secs(2 * 3600)));
        // Trip the clock: the first segment reads it within [`super::CLOCK_EVERY`] iterations.
        assert_eq!(
            super::rm_operand_gate(&policy, &words, None, dir.path(), &[]),
            None
        );
        assert!(
            super::DECISION
                .with(std::cell::Cell::get)
                .is_some_and(|bounds| bounds.out_of_time)
        );
        super::TICKS.with(|ticks| ticks.set(0));
        let jobs = super::FS_JOBS_STARTED.with(std::cell::Cell::get);
        for _ in 0..1_000 {
            assert_eq!(
                super::rm_operand_gate(&policy, &words, None, dir.path(), &[]),
                None
            );
        }
        let ticks = super::TICKS.with(std::cell::Cell::get);
        let jobs_after = super::FS_JOBS_STARTED.with(std::cell::Cell::get);
        super::TEST_CLOCK_SKEW.with(|skew| skew.set(Duration::ZERO));
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        assert!(ticks <= 1_000, "{ticks}");
        assert_eq!(jobs_after, jobs);
    }

    /// Round-7 Grok L: a full cwd→device map keeps the cwds on a device in backoff, so learning a 1025th cwd does not
    /// drop an active backoff.
    #[test]
    fn a_full_device_map_keeps_active_backoffs() {
        use std::path::{Path, PathBuf};
        let mut backoff = super::Backoff::default();
        let now = std::time::Instant::now();
        let hung = Path::new("/u50/hung");
        backoff.learn(hung, Some(7));
        backoff
            .until
            .insert(super::FsKey::Device(7), now + Duration::from_secs(30));
        for n in 0..super::DEVICES_CAP as u64 {
            backoff.learn(&PathBuf::from(format!("/u50/{n}")), Some(n + 100));
        }
        assert!(backoff.holds(hung, now));
        assert!(backoff.devices.len() <= super::DEVICES_CAP);
    }

    /// Round-8 L5: a device map full of cwds whose devices are all in active backoff learns nothing new, so it never
    /// passes [`super::DEVICES_CAP`]; every active backoff still holds.
    #[test]
    fn a_device_map_full_of_active_backoffs_stays_capped() {
        use std::path::PathBuf;
        let mut backoff = super::Backoff::default();
        let now = std::time::Instant::now();
        for n in 0..super::DEVICES_CAP as u64 {
            backoff.learn(&PathBuf::from(format!("/u50/{n}")), Some(n));
            backoff
                .until
                .insert(super::FsKey::Device(n), now + Duration::from_secs(30));
        }
        for n in 0..100u64 {
            backoff.learn(&PathBuf::from(format!("/u50/new{n}")), Some(5_000 + n));
        }
        assert_eq!(backoff.devices.len(), super::DEVICES_CAP);
        assert!(backoff.holds(&PathBuf::from("/u50/0"), now));
    }

    /// Round-8 M1: a 400 KB word of repeated `$PWD` under a 1 KiB cwd (some 100 MB expanded) is not expanded: the value
    /// stops at [`super::FORM_CAP`], so no new form comes of it, while a word just under the cap still expands. The 1.0.50
    /// forms still bind (here the raw command against a deny rule).
    #[test]
    fn a_huge_pwd_repeat_word_is_not_expanded() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let cwd = std::path::PathBuf::from(format!("/{}", vec!["c".repeat(127); 8].join("/")));
        assert!(cwd.as_os_str().len() >= 1_000);
        let word = "$PWD".repeat(100_000);
        assert_eq!(super::expand_word(&word, &cwd, None, None), None);
        let fits = "$PWD".repeat(super::FORM_CAP / cwd.as_os_str().len());
        assert!(
            super::expand_word(&fits, &cwd, None, None)
                .is_some_and(|value| value.len() <= super::FORM_CAP)
        );
        // A new form would come only of the expansion (`Bash(rm /c*)`): none does.
        let rule = parse_permission_rule("Bash(rm /c*)", RuleAction::Deny).unwrap();
        let policy =
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![rule]));
        let words = ["rm".to_owned(), word.clone()];
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        let decided = super::rm_operand_gate(&policy, &words, Some(&[false, true]), &cwd, &[]);
        assert_eq!(decided, None);
        // The written word still binds through the 1.0.50 forms.
        let rule = parse_permission_rule("Bash(rm *PWD*)", RuleAction::Deny).unwrap();
        let policy =
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![rule]));
        let rc = policy.evaluate_bash_command_gate_in(&format!("rm {word}"), Some(&cwd));
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        assert!(matches!(rc, Some(super::GateDecision::Reject(_))), "{rc:?}");
    }

    /// Round-9 M: the expanded values are charged to the decision's budget, so ~1,580 words of `$PWD`x63 under a 1 KiB
    /// cwd (some 100 MB expanded) keep at most [`super::NEW_FORM_CHECKS_CAP`] of them, and a word past it gives no new
    /// form (it does when it comes early). The 1.0.50 forms still bind.
    #[test]
    fn expanded_values_are_charged_to_the_decision_budget() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let cwd = std::path::PathBuf::from(format!("/{}", vec!["c".repeat(127); 8].join("/")));
        assert_eq!(cwd.as_os_str().len(), 1_024);
        let filler = "$PWD".repeat(63);
        let last = format!("{}/u50m9", "$PWD".repeat(62));
        // The expanded value is in the cwd: a rule reaches its absolute spelling exactly, not through a wildcard.
        let target = format!("{}/u50m9", cwd.display().to_string().repeat(62));
        let rule = parse_permission_rule(&format!("Bash(rm {target})"), RuleAction::Deny).unwrap();
        let policy =
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![rule]));
        let gate = |fillers: usize| {
            let words: Vec<String> = std::iter::once("rm".to_owned())
                .chain(std::iter::repeat_n(filler.clone(), fillers))
                .chain(std::iter::once(last.clone()))
                .collect();
            assert!(words.iter().map(String::len).sum::<usize>() < 410_000);
            let spelled = vec![true; words.len()];
            super::EXPANDED_KEPT.with(|kept| kept.set(0));
            let scope = super::decision_scope();
            let decided = super::rm_operand_gate(&policy, &words, Some(&spelled), &cwd, &[]);
            let spent = spent();
            drop(scope);
            (
                decided,
                spent,
                super::EXPANDED_KEPT.with(std::cell::Cell::get),
            )
        };
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        let (early, _, _) = gate(2);
        let (late, spent, kept) = gate(1_580);
        eprintln!("u50-rm2 1,580 x $PWD*63: {kept} bytes kept, {spent} charged");
        assert!(
            matches!(early, Some(super::GateDecision::Reject(_))),
            "{early:?}"
        );
        assert_eq!(late, None);
        assert!(kept <= super::NEW_FORM_CHECKS_CAP, "{kept}");
        assert!(kept > super::NEW_FORM_CHECKS_CAP / 2, "{kept}");
        assert!(spent <= super::NEW_FORM_CHECKS_CAP, "{spent}");
        // The written words still bind through the 1.0.50 forms.
        let rule = parse_permission_rule("Bash(rm *u50m9*)", RuleAction::Deny).unwrap();
        let policy =
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![rule]));
        let command = format!("rm {} {last}", vec![filler.as_str(); 1_580].join(" "));
        let rc = policy.evaluate_bash_command_gate_in(&command, Some(&cwd));
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        assert!(matches!(rc, Some(super::GateDecision::Reject(_))), "{rc:?}");
    }

    /// Round-9 Grok H, settled by measurement: the glob crate's `*` gives up the whole match once a later `*` runs off
    /// the end, so `*a` x25 then `*b` against `rm ` + 24 a's + `b` is linear, not exponential (e^24 calls).
    #[test]
    fn many_star_groups_match_in_linear_time() {
        for groups in [20, 25, 30] {
            let pattern = glob::Pattern::new(&format!("{}*b", "*a".repeat(groups))).unwrap();
            for text in [
                format!("rm {}b", "a".repeat(groups - 1)),
                format!("rm {}", "a".repeat(groups - 1)),
                format!("rm {}b", "ab".repeat(groups - 1)),
                format!("rm {}", "a".repeat(100_000)),
            ] {
                let started = std::time::Instant::now();
                let matched =
                    super::glob_matches(&text, super::MatchContext::Freeform, Some(&pattern));
                let took = started.elapsed();
                eprintln!(
                    "u50-rm2 glob {groups} groups x {} bytes: {matched} in {took:?}",
                    text.len()
                );
                assert!(took < Duration::from_secs(1), "{took:?}");
            }
        }
    }

    /// Round-9 Astra H2: with `HOME` /z, deny `rm /z/*` + 30,000 a's + `[b]` against `rm "$HOME/<60,000 a's>"` is some
    /// 9e8 comparisons in one glob match. The match is charged its estimate first, which the budget cannot cover, so it
    /// is skipped: quick, no new-form deny. The 1.0.50 forms still bind.
    #[test]
    fn a_quadratic_glob_match_is_charged_before_it_runs() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let cwd = std::path::PathBuf::from("/work");
        let deny = format!("Bash(rm /z/*{}[b])", "a".repeat(30_000));
        let policy = crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![
            parse_permission_rule(&deny, RuleAction::Deny).unwrap(),
        ]));
        let word = format!("\"$HOME/{}\"", "a".repeat(60_000));
        let words = ["rm".to_owned(), word.clone()];
        super::TEST_HOME.with(|home| *home.borrow_mut() = Some(Some("/z".into())));
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        let scope = super::decision_scope();
        let started = std::time::Instant::now();
        let decided = super::rm_operand_gate(&policy, &words, Some(&[false, true]), &cwd, &[]);
        let took = started.elapsed();
        let spent = spent();
        drop(scope);
        eprintln!("u50-rm2 quadratic glob: {took:?}, {spent} charged");
        assert_eq!(decided, None);
        assert!(spent <= super::NEW_FORM_CHECKS_CAP, "{spent}");
        assert!(took < Duration::from_secs(1), "{took:?}");
        // The written word still binds through the 1.0.50 forms.
        let rule = parse_permission_rule("Bash(rm *HOME*)", RuleAction::Deny).unwrap();
        let policy =
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![rule]));
        let rc = policy.evaluate_bash_command_gate_in(&format!("rm {word}"), Some(&cwd));
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        super::TEST_HOME.with(|home| *home.borrow_mut() = None);
        assert!(matches!(rc, Some(super::GateDecision::Reject(_))), "{rc:?}");
    }

    /// Round-8 L4: an in-cwd path whose non-UTF-8 bytes each become a 3-byte U+FFFD is capped and charged on its
    /// converted length: no form over [`super::FORM_CAP`] is built, and every byte built was charged.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_in_cwd_path_is_capped_on_its_converted_length() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        use std::os::unix::ffi::OsStrExt;
        let mut bytes = b"/u50l4".to_vec();
        for _ in 0..110 {
            bytes.push(b'/');
            bytes.extend([0xff; 200]);
        }
        let cwd = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(&bytes));
        assert!(cwd.as_os_str().len() < super::FORM_CAP);
        assert!(cwd.to_string_lossy().len() > super::FORM_CAP);
        let rule = parse_permission_rule("Bash(rm -rf /u50l4/*)", RuleAction::Deny).unwrap();
        let policy =
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![rule]));
        let words: Vec<String> = ["rm", "-rf", "."].map(str::to_owned).into();
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        super::FORM_BYTES_MAX.with(|max| max.set(0));
        super::FORM_BYTES_TOTAL.with(|total| total.set(0));
        let scope = super::decision_scope();
        let _ = super::rm_operand_gate(&policy, &words, None, &cwd, &[]);
        let spent = spent();
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        let longest = super::FORM_BYTES_MAX.with(std::cell::Cell::get);
        let total = super::FORM_BYTES_TOTAL.with(std::cell::Cell::get);
        assert!(longest <= super::FORM_CAP, "{longest}");
        assert!(total <= spent, "{total} built, {spent} charged");
    }

    /// Round-6 M3: some 1 MB of junk operands that alone spend past [`super::NEW_FORM_CHECKS_CAP`] cannot starve the
    /// operand after them: each operand's own forms get a fair share of what is left, so `secret` at the end is still
    /// denied (round-7: without a floor).
    #[test]
    fn padding_operands_cannot_starve_a_later_operand() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let dir = tempfile::tempdir().unwrap();
        let rules = std::iter::once("Bash(rm -rf secret)".to_owned())
            .chain((0..15).map(|k| format!("Bash(rm -rf u50pad{k}*)")))
            .map(|rule| parse_permission_rule(&rule, RuleAction::Deny).unwrap())
            .collect();
        let policy = crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(rules));
        let words: Vec<String> = ["rm", "-rf"]
            .into_iter()
            .map(str::to_owned)
            .chain((0..150_000).map(|i| format!("p{i}")))
            .chain(["secret".to_owned()])
            .collect();
        // The filesystem facts of many operands take long on a loaded host: no timeout here.
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        let scope = super::decision_scope();
        let decided = super::rm_operand_gate(&policy, &words, None, dir.path(), &[]);
        let spent = spent();
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        assert!(
            spent > super::NEW_FORM_CHECKS_CAP / 2,
            "the padding spends most of the cap: {spent}"
        );
        assert!(spent <= super::NEW_FORM_CHECKS_CAP, "{spent}");
        assert!(matches!(decided, Some(super::GateDecision::Reject(_))));
    }

    /// Round-6 Astra H2: an operand with a large fold group (here 20,000 spellings and in-cwd paths) under 200 scoped
    /// rules stops building forms once its work is spent, rather than building every spelling and path per rule.
    #[test]
    fn a_large_fold_group_stops_building_when_spent() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap().join("u50fold");
        std::fs::create_dir(&cwd).unwrap();
        let rules = (0..200)
            .map(|k| {
                let rule = format!("Bash(rm -rf {}/zzz{k}*)", cwd.display());
                parse_permission_rule(&rule, RuleAction::Deny).unwrap()
            })
            .collect();
        let policy = crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(rules));
        let words: Vec<String> = ["rm", "-rf", "a"].map(str::to_owned).into();
        super::FORMS_BUILT.with(|built| built.set(0));
        // The filesystem facts of many operands take long on a loaded host: no timeout here.
        super::TEST_FS_BUDGET.with(|budget| budget.set(Some(Duration::from_secs(3600))));
        let scope = super::decision_scope();
        let started = std::time::Instant::now();
        let decided = super::rm_operand_gate(&policy, &words, None, &cwd, &[]);
        let took = started.elapsed();
        let spent = spent();
        drop(scope);
        super::TEST_FS_BUDGET.with(|budget| budget.set(None));
        let built = super::FORMS_BUILT.with(std::cell::Cell::get);
        assert!(decided.is_none());
        assert!(spent > super::NEW_FORM_CHECKS_CAP / 2, "{spent}");
        assert!(spent <= super::NEW_FORM_CHECKS_CAP, "{spent}");
        // Unbounded: 2 leads x (20,000 spellings + 20,000 paths x 200 rules), some 8 million forms.
        assert!(built < 100_000, "{built}");
        assert!(took < Duration::from_secs(120), "{took:?}");
    }

    /// Round-5 Astra H, Grok M: with `HOME` set but empty bash expands `~` to nothing (`rm ~/secret` removes
    /// `/secret`), never to the user database's home.
    #[cfg(unix)]
    #[test]
    fn an_empty_home_variable_makes_tilde_empty() {
        use crate::permission::rules::parse_permission_rule;
        use crate::permission::types::{PermissionConfig, RuleAction};
        let _serial = super::SELF_TESTS.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let policy = |rule: &str| {
            crate::permission::policy::CompiledPolicy::new(PermissionConfig::new(vec![
                parse_permission_rule(rule, RuleAction::Deny).unwrap(),
            ]))
        };
        super::USER_HOMES.lock().unwrap().insert(
            super::SELF.to_owned(),
            super::Known::Home("/home/u50passwd".to_owned()),
        );
        super::TEST_HOME.with(|home| *home.borrow_mut() = Some(Some("".into())));
        let words = ["rm".to_owned(), "~/secret".to_owned()];
        let gate = |rule: &str| {
            super::rm_operand_gate(&policy(rule), &words, Some(&[false, true]), dir.path(), &[])
        };
        let root = gate("Bash(rm /secret)");
        let passwd = gate("Bash(rm /home/u50passwd/secret)");
        super::TEST_HOME.with(|home| *home.borrow_mut() = None);
        super::USER_HOMES.lock().unwrap().remove(super::SELF);
        assert!(root.is_some());
        assert!(passwd.is_none());
    }
}
