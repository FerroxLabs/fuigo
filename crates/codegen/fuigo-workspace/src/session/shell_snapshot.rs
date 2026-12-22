//! F3 (G-14): per-turn workspace tree snapshots of raw bytes, so `/rewind` can restore what shell commands changed.
//!
//! Git objects and trees live in a private index and object directory inside the session folder
//! (`<session_dir>/shell_snapshots/`); nothing is written to the user's `.git`. Git converts nothing: objects are the
//! on-disk bytes (`hash-object --no-filters`), restored with `cat-file blob`. Fuigo's in-memory stat cache, not
//! `git status`, decides what changed, so an EOL-only or `ident`-only rewrite is a change. Every git call is built by
//! `git_command_in(repo_root)`, so an untrusted repo root runs no git at all.
//!
//! Paths: git speaks repo-root-relative paths; everything this module returns or takes is session-cwd-relative.
//! [`ShellSnapshotStore::to_session_path`] and [`ShellSnapshotStore::to_repo_path`] are the only conversions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use tokio::io::AsyncWriteExt;

use super::file_state::{FileIdentity, ShellWindow, SkipReason, SkippedPath};

#[cfg(unix)]
#[path = "detached_git.rs"]
mod detached_git;

/// A regular file over this size is not saved.
pub const MAX_FILE_BYTES: u64 = 16 << 20;
/// Bytes of files hashed in one pass, past which the rest of the pass is skipped.
pub const MAX_NEW_BYTES: u64 = 128 << 20;
/// Paths hashed in one warm pass, past which the rest of the pass is skipped.
pub const MAX_WARM_PATHS: usize = 20_000;
/// The private store's size, past which snapshots turn off for the session.
pub const MAX_STORE_BYTES: u64 = 2 << 30;
/// A warm snapshot slower than this, twice, turns snapshots off for the session. Unit tests run many git-heavy
/// suites side by side on a loaded box, so they get a bound no healthy pass reaches.
/// Downstream test builds (fuigo-shell, via `test-support`) get 30 s (R-45 (d)); production is 3 s.
pub const SLOW_SNAPSHOT: Duration = Duration::from_secs(if cfg!(test) {
    600
} else if cfg!(feature = "test-support") {
    30
} else {
    3
});

/// The store's folder inside the session folder.
pub const STORE_DIR: &str = "shell_snapshots";

/// Copy of `DEFAULT_EXCLUDES_BLOCK` (`git.rs`, private there); a test keeps the two byte-identical.
/// Matched in process: pathspec exclude magic is not used, so a literal-pathspec setting cannot turn it off.
const DEFAULT_EXCLUDES_BLOCK: &str = "\
# fuigo default excludes (local-only; seeded by the workspace git_commit op)
.fuigo/
node_modules/
.env
.env.*
dist/
build/
out/
.next/
.nuxt/
.svelte-kit/
.turbo/
.cache/
.parcel-cache/
coverage/
__pycache__/
*.pyc
.venv/
venv/
.pnpm-store/
.DS_Store
npm-debug.log*
yarn-debug.log*
yarn-error.log*
";

/// Basenames that are never read, whether or not git ignores them. Matched ignoring case: `.ENV` or `KEY.PEM` on a
/// case-insensitive disk is the same secret.
const SECRET_NAMES: &[&str] = &[
    ".env",
    ".env.*",
    ".envrc",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "*.jks",
    "*.keystore",
    "*.kdbx",
    "*.ppk",
    "id_rsa*",
    "id_dsa*",
    "id_ecdsa*",
    "id_ed25519*",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".git-credentials",
    "credentials.json",
    "auth.json",
];

/// Why a session takes no snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisabledReason {
    NotGit,
    NotLocal,
    Untrusted,
    Slow,
    StoreFull,
    FeatureOff,
    Headless,
}

/// What one snapshot saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotOutcome {
    pub tree: String,
    pub head: Option<String>,
    /// Session-relative paths this pass did not save.
    pub skipped: Vec<SkippedPath>,
    /// Every session path this pass cannot vouch for (its skips and git-ignored entries) with its lstat, so a window
    /// keeps only the ones that differ between its two passes (R-11(d)). In memory only.
    unknown: BTreeMap<String, (SkipReason, Option<StatKey>)>,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("shell snapshots are off for this session ({0:?})")]
    Disabled(DisabledReason),
    #[error(transparent)]
    Git(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
}

/// One path that differs between a window's start and end trees (session-relative).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
    /// `(mode, blob)` at the start of the window; `None` = absent, unless `unknown` says the start was not observed.
    pub before: Option<(u32, String)>,
    /// `(mode, blob)` at the end of the window; `None` = absent.
    pub after: Option<(u32, String)>,
    /// R-23: the start state is Unknown (a skipped path at or above it, or a link or non-folder on its way). Never a
    /// restore target: a conflict in the preview and a not-restored line in the result.
    pub unknown: Option<SkipReason>,
}

/// A path's state now (R-23): its git mode and raw blob id, positively absent (ENOENT on the no-follow walk from the repo root), or
/// unknown (a link or non-folder on the way, a folder or special file at the path, or any error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathState {
    Present(u32, String),
    Absent,
    Unknown,
}

/// Test-only switches that turn one Unknown case off, so the R-23 invariant test can prove each case is load-bearing.
/// Every production build reads them as "on".
pub(crate) mod knob {
    pub(crate) const LINK_OR_NON_FOLDER: u32 = 1;
    pub(crate) const SKIPPED_ANCESTOR: u32 = 2;
    pub(crate) const IGNORED: u32 = 4;
    pub(crate) const SCOPE_ANCESTOR: u32 = 8;
    pub(crate) const GITLINK: u32 = 16;
    pub(crate) const NESTED_REPO: u32 = 32;
    pub(crate) const SPECIAL_FILE: u32 = 64;
    pub(crate) const CTIME_GUARD: u32 = 128;
    #[cfg(test)]
    pub(crate) const ALL: [(&str, u32); 8] = [
        ("link or non-folder component", LINK_OR_NON_FOLDER),
        ("skipped ancestor", SKIPPED_ANCESTOR),
        ("ignored by git", IGNORED),
        ("scope inside a skipped folder", SCOPE_ANCESTOR),
        ("gitlink folder", GITLINK),
        ("nested repo", NESTED_REPO),
        ("special file", SPECIAL_FILE),
        ("ctime guard", CTIME_GUARD),
    ];
    /// Process-wide (passes run on blocking and stat threads); only tests that run in a process of their own set it.
    #[cfg(test)]
    pub(crate) static OFF: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
}

/// Whether the Unknown case `_bit` is on (always, outside the R-23 mutation test).
#[inline]
fn on(_bit: u32) -> bool {
    #[cfg(test)]
    return knob::OFF.load(std::sync::atomic::Ordering::SeqCst) & _bit == 0;
    #[cfg(not(test))]
    true
}

/// The window a start (and, when captured, end) snapshot describe. `skipped` holds the paths either pass could not
/// vouch for whose state differs between the two passes; an unchanged skip is in neither tree, so it is dropped. With
/// no end pass the whole window is unknown and `skipped` is empty.
pub fn shell_window(
    start: &SnapshotOutcome,
    started_at: DateTime<Utc>,
    end: Option<(&SnapshotOutcome, DateTime<Utc>)>,
    scope: &str,
) -> ShellWindow {
    let mut skipped: BTreeMap<&String, SkipReason> = BTreeMap::new();
    if let Some((e, _)) = end {
        for (p, s) in start.unknown.iter().chain(&e.unknown) {
            if start.unknown.get(p) != e.unknown.get(p) {
                skipped.entry(p).or_insert(s.0);
            }
        }
    }
    ShellWindow {
        start_tree: start.tree.clone(),
        end_tree: end.map(|(e, _)| e.tree.clone()),
        started_at,
        ended_at: end.map(|(_, at)| at),
        scope: scope.to_owned(),
        head_before: start.head.clone(),
        head_after: end.and_then(|(e, _)| e.head.clone()),
        skipped: skipped
            .into_iter()
            .map(|(path, reason)| SkippedPath {
                path: path.clone(),
                reason,
                end_only: !start.unknown.contains_key(path),
            })
            .collect(),
    }
}

/// Why restore left a file it was asked to delete: the file's ctime or birth time is not later than the window start
/// (R-23). Its state before the turn is Unknown, never a delete target.
pub const BEFORE_WINDOW: &str = "it was there before the turn, so Fuigo cannot tell what it held";

/// Why restore left a file it was asked to write: a folder that holds files is at its path now (a file that became a
/// folder). Unknown (R-23): a not-restored line, never a failure.
pub const NOW_A_FOLDER: &str = "it is now a folder that holds files";

/// Why restore left a file that matched what the turn left there when the rewind checked it, and changed before the
/// rewind reached it: something else is writing it, so it is left as it is.
pub const CHANGED_DURING_REWIND: &str =
    "it changed while the rewind was running, so Fuigo left it as it is";

/// For `w`, why a session path is Unknown at its start: a skipped path at or above it, at any level (`""` is the whole
/// scope). `None` = the window vouches for it.
pub fn window_skips(w: &ShellWindow) -> impl Fn(&str) -> Option<SkipReason> + '_ {
    let at: HashMap<&str, SkipReason> = w
        .skipped
        .iter()
        .filter(|s| !s.end_only)
        .map(|s| (s.path.as_str(), s.reason))
        .collect();
    move |path: &str| {
        if let Some(r) = at.get("").or_else(|| at.get(path)) {
            return Some(*r);
        }
        if !on(knob::SKIPPED_ANCESTOR) {
            return None;
        }
        path.match_indices('/')
            .find_map(|(i, _)| at.get(&path[..i]).copied())
    }
}

/// One pass's result, as a spawned task returns it.
pub type PassResult = std::result::Result<SnapshotOutcome, SnapshotError>;

/// A session's snapshot lifecycle (F3 §3.3), held on its `FileStateTracker` and driven by the shell: spawned at prompt
/// start, joined before the first tool, ended at prompt end. A pass is never aborted (`snapshot()` is not cancel-safe
/// mid-pass); one left running past its bound is kept here and awaited before the next.
#[derive(Debug, Default)]
pub struct ShellSnapshotSession {
    /// The store once opened; `Err` = why the session takes no snapshots.
    pub store: Option<std::result::Result<std::sync::Arc<ShellSnapshotStore>, DisabledReason>>,
    /// The running prompt's start pass and when it began.
    pub pending_start: Option<(DateTime<Utc>, tokio::task::JoinHandle<PassResult>)>,
    /// The running prompt's joined start pass.
    pub start: Option<(DateTime<Utc>, SnapshotOutcome)>,
    /// A pass still running past its bound.
    pub pending_end: Option<tokio::task::JoinHandle<PassResult>>,
    /// A shell, MCP or subagent tool ran in the running prompt (the P-29 floor).
    pub shell_ran: bool,
    /// A command hook ran between prompts, on any event (R-45 (b)): the next prompt end marks its prompt shell-unknown.
    pub hook_ran: bool,
    /// A prompt is open (from its input, before `UserPromptSubmit`, to its end): a command hook then sets
    /// `hook_ran_in_turn`, bound to that prompt. A prompt that never reaches its end (`!cmd`, a blocked or invalid
    /// prompt, a cancel) drops it on its way out (R-55 (c)).
    pub turn_open: bool,
    pub hook_ran_in_turn: bool,
    /// The one "shell snapshots are off" line was shown.
    pub off_noted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatKey {
    dev: u64,
    size: u64,
    mtime: SystemTime,
    ctime: i128,
    ino: u64,
    mode: u32,
}

#[derive(Debug, Clone)]
struct Cached {
    key: StatKey,
    /// Start of the pass that cached it: an mtime not older than this is racy (git's racy-clean rule).
    pass_start: SystemTime,
}

#[derive(Debug, Default)]
struct State {
    /// Repo-relative path -> what the private index holds for it. Empty = first pass.
    stat: HashMap<String, Cached>,
    first_pass_done: bool,
    slow_strikes: u8,
    disabled: Option<DisabledReason>,
    temp_seq: u64,
}

/// One per session; methods serialise on an internal lock (the private index is single-writer).
#[derive(Debug)]
pub struct ShellSnapshotStore {
    dir: PathBuf,
    repo_root: PathBuf,
    objects: PathBuf,
    /// The user's object store (`<common dir>/objects`), read as an alternate.
    alternates: PathBuf,
    scope: String,
    state: tokio::sync::Mutex<State>,
}

#[cfg(test)]
pub(crate) static GIT_SPAWNS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Test hook: runs after the first hash and before the write pass.
#[cfg(test)]
pub(crate) static BEFORE_WRITE: std::sync::Mutex<Option<Box<dyn Fn() + Send>>> =
    std::sync::Mutex::new(None);

/// The folder one pass writes its new objects to. Dropped, it removes every object still in it: the ones a failed or
/// rejected write left. Kept objects move to the store first.
struct Incoming(PathBuf);

impl Incoming {
    fn new(dir: PathBuf) -> Result<Incoming> {
        std::fs::create_dir_all(&dir).context("make the incoming object folder")?;
        Ok(Incoming(dir))
    }

    /// Move `id` into `objects` when this pass created it; an id this pass did not write is already in a store.
    fn keep(&self, id: &str, objects: &Path) -> Result<()> {
        if id.len() <= 2 {
            return Ok(());
        }
        let from = self.0.join(&id[..2]).join(&id[2..]);
        if from.symlink_metadata().is_err() {
            return Ok(());
        }
        let to = objects.join(&id[..2]);
        std::fs::create_dir_all(&to).context("keep a saved object")?;
        std::fs::rename(&from, to.join(&id[2..])).context("keep a saved object")
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Test hook: runs after the stat pass and before any file is hashed.
#[cfg(test)]
pub(crate) static BEFORE_HASH: std::sync::Mutex<Option<Box<dyn Fn() + Send>>> =
    std::sync::Mutex::new(None);

fn judged_git(dir: &Path) -> std::result::Result<tokio::process::Command, DisabledReason> {
    let cmd = fuigo_tty_utils::git_command_in(dir).map_err(|_| DisabledReason::Untrusted)?;
    #[cfg(test)]
    GIT_SPAWNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    Ok(tokio::process::Command::from(cmd))
}

/// Run `cmd`, feeding `input` on stdin when given; stdout on success.
async fn run(cmd: tokio::process::Command, input: Option<Vec<u8>>) -> Result<Vec<u8>> {
    Ok(run_full(cmd, input).await?.0)
}

/// [`run`], also returning stderr (git's warnings).
async fn run_full(
    mut cmd: tokio::process::Command,
    input: Option<Vec<u8>>,
) -> Result<(Vec<u8>, Vec<u8>)> {
    #[cfg(unix)]
    match detached_git::spawn(cmd.as_std(), input.is_some()) {
        Ok(child) => {
            let (out, fed) = child.output(input).await.context("wait for git")?;
            return finished(out, fed);
        }
        Err(error) => tracing::debug!(%error, "git not started through posix_spawn; forking"),
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.kill_on_drop(true);
    #[allow(clippy::disallowed_methods)]
    // awaited to exit below; kill_on_drop ends it if a snapshot is cancelled
    let mut child = cmd.spawn().context("spawn git")?;
    let feeder = match (input, child.stdin.take()) {
        (Some(bytes), Some(mut stdin)) => Some(tokio::spawn(async move {
            let r = stdin.write_all(&bytes).await;
            drop(stdin);
            r
        })),
        _ => None,
    };
    let out = child.wait_with_output().await.context("wait for git")?;
    let fed = match feeder {
        Some(feeder) => feeder.await.context("git stdin feeder")?,
        None => Ok(()),
    };
    finished(out, fed)
}

/// git's stdout and stderr, unless it failed or its input did not reach it.
fn finished(out: std::process::Output, fed: std::io::Result<()>) -> Result<(Vec<u8>, Vec<u8>)> {
    fed.context("feed git stdin")?;
    if !out.status.success() {
        bail!(
            "git failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok((out.stdout, out.stderr))
}

fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|b| *b == 0).filter(|f| !f.is_empty())
}

fn utf8(bytes: &[u8]) -> Result<String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| anyhow!("git printed a non-UTF-8 path"))
}

/// `--stdin-paths` is line based: a name with a control character or a leading `"` is fed C-quoted (git unquotes it).
fn stdin_path_line(path: &str, out: &mut Vec<u8>) {
    if !path.starts_with('"') && !path.bytes().any(|b| b < 0x20 || b == 0x7f) {
        out.extend_from_slice(path.as_bytes());
    } else {
        out.push(b'"');
        for b in path.bytes() {
            match b {
                b'"' => out.extend_from_slice(b"\\\""),
                b'\\' => out.extend_from_slice(b"\\\\"),
                b'\n' => out.extend_from_slice(b"\\n"),
                b'\t' => out.extend_from_slice(b"\\t"),
                b'\r' => out.extend_from_slice(b"\\r"),
                b if b < 0x20 || b == 0x7f => {
                    out.extend_from_slice(format!("\\{b:03o}").as_bytes())
                }
                b => out.push(b),
            }
        }
        out.push(b'"');
    }
    out.push(b'\n');
}

fn patterns(lines: &[&str]) -> Vec<(glob::Pattern, bool)> {
    lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            let dir_only = l.ends_with('/');
            glob::Pattern::new(l.trim_end_matches('/'))
                .ok()
                .map(|p| (p, dir_only))
        })
        .collect()
}

/// `DEFAULT_EXCLUDES_BLOCK` (gitignore semantics: no inner slash, so any level; a trailing slash matches folders only)
/// or the secret-name list.
fn is_secret_or_excluded(repo_path: &str) -> bool {
    static EXCLUDES: std::sync::OnceLock<Vec<(glob::Pattern, bool)>> = std::sync::OnceLock::new();
    static SECRETS: std::sync::OnceLock<Vec<(glob::Pattern, bool)>> = std::sync::OnceLock::new();
    let excludes =
        EXCLUDES.get_or_init(|| patterns(&DEFAULT_EXCLUDES_BLOCK.lines().collect::<Vec<_>>()));
    let secrets = SECRETS.get_or_init(|| patterns(SECRET_NAMES));
    let parts: Vec<&str> = repo_path.split('/').collect();
    let (base, dirs) = parts.split_last().unwrap_or((&"", &[]));
    excludes
        .iter()
        .any(|(p, dir_only)| dirs.iter().any(|d| p.matches(d)) || (!dir_only && p.matches(base)))
        || secrets.iter().any(|(p, _)| {
            p.matches_with(
                base,
                glob::MatchOptions {
                    case_sensitive: false,
                    ..Default::default()
                },
            )
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File { exec: bool },
    Link,
    Dir,
    Other,
}

/// What the walk saw at one path (R-23): `Ok(Some(..))` = present, `Ok(None)` = positively absent (ENOENT reached by
/// the no-follow walk from the repo root), `Err(())` = unknown (a link or non-folder on the way, or any other error).
type Seen = std::result::Result<Option<(Kind, StatKey)>, ()>;

/// `f` over `items` in parallel chunks (as git's preload-index does), in order; each worker gets one chunk.
fn par_chunks<T: Sync, R: Send>(items: &[T], f: impl Fn(&[T]) -> Vec<R> + Sync) -> Vec<R> {
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(8);
    let chunk = items.len().div_ceil(workers).max(256);
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = items.chunks(chunk).map(|c| s.spawn(move || f(c))).collect();
        handles
            .into_iter()
            .flat_map(|h| {
                h.join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    par_chunks(items, |c| c.iter().map(&f).collect())
}

/// The state of every repo path under `root` (R-23). Each path is reached from one held `root` handle by
/// `openat(O_DIRECTORY|O_NOFOLLOW)` per folder and `fstatat(AT_SYMLINK_NOFOLLOW)` on its name; paths are walked in sorted
/// order so each worker keeps the handles of the folder it is in. Nothing is read through a linked folder.
fn stat_all(root: &Path, paths: &[String]) -> Vec<Seen> {
    let mut order: Vec<usize> = (0..paths.len()).collect();
    order.sort_by(|a, b| paths[*a].cmp(&paths[*b]));
    let mut out: Vec<Seen> = vec![Err(()); paths.len()];
    let Ok(root_dir) = walk::Dir::root(root) else {
        return out; // the repo root itself cannot be opened: every path is unknown
    };
    let seen = par_chunks(&order, |chunk| {
        // The open folders from the root down to the folder of the last path: (repo-relative name, handle or state).
        let mut stack: Vec<(&str, std::result::Result<walk::Dir, Seen>)> = Vec::new();
        chunk
            .iter()
            .map(|&i| {
                let p = paths[i].as_str();
                let (dir, name) = p.rsplit_once('/').unwrap_or(("", p));
                while let Some((top, _)) = stack.last()
                    && !(dir == *top || dir.starts_with(&format!("{top}/")))
                {
                    stack.pop();
                }
                let mut at = stack.last().map_or(0, |(top, _)| top.len() + 1);
                while at <= dir.len() && !dir.is_empty() {
                    if let Some((_, Err(state))) = stack.last() {
                        return (i, *state);
                    }
                    let end = dir[at..].find('/').map_or(dir.len(), |j| at + j);
                    let parent = stack
                        .last()
                        .map_or(&root_dir, |(_, d)| d.as_ref().unwrap_or(&root_dir));
                    stack.push((&dir[..end], parent.child(&dir[at..end])));
                    at = end + 1;
                }
                match stack.last() {
                    Some((_, Err(state))) => (i, *state),
                    Some((_, Ok(d))) => (i, d.stat(name)),
                    None => (i, root_dir.stat(name)),
                }
            })
            .collect()
    });
    for (i, s) in seen {
        out[i] = s;
    }
    out
}

/// The no-follow walk's folder handles.
#[cfg(unix)]
mod walk {
    use super::{Kind, Seen, StatKey, knob, on};
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    const DIR_FLAGS: i32 = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    pub(super) struct Dir(OwnedFd);

    fn errno() -> Option<i32> {
        std::io::Error::last_os_error().raw_os_error()
    }

    impl Dir {
        pub(super) fn root(root: &Path) -> std::io::Result<Dir> {
            let c = CString::new(root.as_os_str().as_bytes())?;
            // SAFETY: a valid NUL-terminated path; the flags never create.
            let fd = unsafe { libc::open(c.as_ptr(), DIR_FLAGS) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: a nonnegative `open` result is one owned fd.
            Ok(Dir(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        /// The child folder's handle, or the state of every path below it: absent on ENOENT only; a link (ELOOP), a
        /// non-folder (ENOTDIR) or any other error is unknown.
        pub(super) fn child(&self, name: &str) -> std::result::Result<Dir, Seen> {
            let c = CString::new(name).map_err(|_| Err(()))?;
            // SAFETY: valid fd and NUL-terminated name; the flags never create.
            let fd = unsafe { libc::openat(self.0.as_raw_fd(), c.as_ptr(), DIR_FLAGS) };
            if fd >= 0 {
                // SAFETY: a nonnegative `openat` result is one owned fd.
                return Ok(Dir(unsafe { OwnedFd::from_raw_fd(fd) }));
            }
            match errno() {
                Some(libc::ENOENT) => Err(Ok(None)),
                Some(libc::ELOOP | libc::ENOTDIR) if !on(knob::LINK_OR_NON_FOLDER) => Err(Ok(None)),
                _ => Err(Err(())),
            }
        }

        /// `fstatat(AT_SYMLINK_NOFOLLOW)` of `name` in this folder.
        #[allow(
            clippy::unnecessary_cast,
            reason = "libc stat field widths differ by platform"
        )]
        pub(super) fn stat(&self, name: &str) -> Seen {
            let Ok(c) = CString::new(name) else {
                return Err(());
            };
            // SAFETY: zeroed `stat` is a valid out-buffer; fd and name are valid.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::fstatat(
                    self.0.as_raw_fd(),
                    c.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if r != 0 {
                return match errno() {
                    Some(libc::ENOENT) => Ok(None),
                    _ => Err(()),
                };
            }
            let mode = st.st_mode as u32;
            let kind = match st.st_mode & libc::S_IFMT {
                libc::S_IFLNK => Kind::Link,
                libc::S_IFDIR => Kind::Dir,
                libc::S_IFREG => Kind::File {
                    exec: mode & 0o111 != 0,
                },
                _ => Kind::Other,
            };
            let mtime = u64::try_from(st.st_mtime).map_or(SystemTime::UNIX_EPOCH, |s| {
                SystemTime::UNIX_EPOCH + Duration::new(s, st.st_mtime_nsec as u32)
            });
            Ok(Some((
                kind,
                StatKey {
                    dev: st.st_dev as u64,
                    size: st.st_size as u64,
                    mtime,
                    ctime: i128::from(st.st_ctime) * 1_000_000_000 + i128::from(st.st_ctime_nsec),
                    ino: st.st_ino as u64,
                    mode,
                },
            )))
        }
    }
}

/// Windows has no `openat`: each folder on the way is checked by `symlink_metadata` before its children are.
#[cfg(not(unix))]
mod walk {
    use super::{Kind, Seen, StatKey, knob, on};
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    pub(super) struct Dir(PathBuf);

    fn seen(path: &Path) -> Seen {
        let m = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(()),
        };
        let ft = m.file_type();
        let kind = if ft.is_symlink() {
            Kind::Link
        } else if ft.is_dir() {
            Kind::Dir
        } else if ft.is_file() {
            Kind::File { exec: false }
        } else {
            Kind::Other
        };
        Ok(Some((
            kind,
            StatKey {
                dev: 0,
                size: m.len(),
                mtime: m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                ctime: 0,
                ino: 0,
                mode: u32::from(m.permissions().readonly()),
            },
        )))
    }

    impl Dir {
        pub(super) fn root(root: &Path) -> std::io::Result<Dir> {
            Ok(Dir(root.to_path_buf()))
        }

        pub(super) fn child(&self, name: &str) -> std::result::Result<Dir, Seen> {
            let path = self.0.join(name);
            match seen(&path) {
                Ok(Some((Kind::Dir, _))) => Ok(Dir(path)),
                Ok(None) => Err(Ok(None)),
                Ok(Some(_)) if !on(knob::LINK_OR_NON_FOLDER) => Err(Ok(None)),
                _ => Err(Err(())),
            }
        }

        pub(super) fn stat(&self, name: &str) -> Seen {
            seen(&self.0.join(name))
        }
    }
}

fn link_target_bytes(path: &Path) -> Result<Vec<u8>> {
    let target = std::fs::read_link(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Ok(target.as_os_str().as_bytes().to_vec())
    }
    #[cfg(not(unix))]
    {
        Ok(target.to_string_lossy().replace('\\', "/").into_bytes())
    }
}

impl ShellSnapshotStore {
    /// Open (or make) the session's store for `cwd`. Refuses with the reason snapshots cannot run here.
    pub async fn open(
        session_dir: &Path,
        cwd: &Path,
    ) -> Result<ShellSnapshotStore, DisabledReason> {
        let mut probe = judged_git(cwd)?;
        probe.args([
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--show-prefix",
        ]);
        let out = run(probe, None).await.map_err(|_| DisabledReason::NotGit)?;
        let text = String::from_utf8(out).map_err(|_| DisabledReason::NotGit)?;
        let mut lines = text.lines();
        let (Some(top), Some(common)) = (lines.next(), lines.next()) else {
            return Err(DisabledReason::NotGit);
        };
        let scope = lines.next().unwrap_or("").trim_end_matches('/').to_owned();
        let repo_root = PathBuf::from(top);
        // The trust judgment is made on the directory git actually runs in.
        judged_git(&repo_root)?;
        let dir = session_dir.join(STORE_DIR);
        let objects = dir.join("objects");
        std::fs::create_dir_all(&objects).map_err(|e| {
            tracing::warn!(error = %e, dir = %dir.display(), "shell snapshot store not created");
            DisabledReason::StoreFull
        })?;
        Ok(ShellSnapshotStore {
            dir,
            repo_root,
            objects,
            alternates: PathBuf::from(common).join("objects"),
            scope,
            state: tokio::sync::Mutex::new(State::default()),
        })
    }

    /// The repo-root-relative cwd prefix this store covers (`""` = the whole repo).
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Why snapshots are off for the session, once a guard turned them off (slow, store full).
    pub async fn disabled(&self) -> Option<DisabledReason> {
        self.state.lock().await.disabled
    }

    /// Session path of a repo path; `None` (logged) for a path outside the scope.
    fn to_session_path(&self, repo_path: &str) -> Option<String> {
        if self.scope.is_empty() {
            return Some(repo_path.to_owned());
        }
        let rest = repo_path
            .strip_prefix(self.scope.as_str())
            .and_then(|r| r.strip_prefix('/'));
        if rest.is_none() {
            tracing::warn!(path = repo_path, scope = %self.scope, "shell snapshot path outside its scope dropped");
        }
        rest.map(str::to_owned)
    }

    /// Session path of a repo path this pass cannot vouch for. One at or above the scope (the session folder is inside
    /// an ignored or skipped folder) is `""`: the whole scope is unknown (R-23).
    fn unknown_session_path(&self, repo_path: &str) -> Option<String> {
        let above = !self.scope.is_empty()
            && (repo_path.is_empty()
                || repo_path == self.scope
                || self
                    .scope
                    .strip_prefix(repo_path)
                    .is_some_and(|r| r.starts_with('/')));
        if above && on(knob::SCOPE_ANCESTOR) {
            return Some(String::new());
        }
        self.to_session_path(repo_path)
    }

    fn to_repo_path(&self, session_path: &str) -> String {
        if self.scope.is_empty() {
            session_path.to_owned()
        } else {
            format!("{}/{session_path}", self.scope)
        }
    }

    fn git(&self, private_index: bool) -> Result<tokio::process::Command> {
        let mut cmd = judged_git(&self.repo_root)
            .map_err(|r| anyhow!("shell snapshots: git refused ({r:?})"))?;
        for var in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
            "GIT_INDEX_FILE",
        ] {
            cmd.env_remove(var);
        }
        if private_index {
            cmd.env("GIT_INDEX_FILE", self.dir.join("index"));
        }
        cmd.env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternates)
            .env("LC_ALL", "C")
            .args([
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
            ]);
        Ok(cmd)
    }

    /// Stage `bytes` in a fresh temp file of the store, made exclusively: an existing file is never reused (R-11(a)).
    fn stage(&self, st: &mut State, bytes: &[u8]) -> Result<PathBuf> {
        loop {
            st.temp_seq += 1;
            let tmp = self
                .dir
                .join(format!("link-{}-{}.tmp", std::process::id(), st.temp_seq));
            // at-rest: verbatim:RewindStore (a link target staged for hash-object, removed right after)
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(mut f) => {
                    if let Err(e) = std::io::Write::write_all(&mut f, bytes) {
                        drop(f);
                        let _ = std::fs::remove_file(&tmp);
                        return Err(e).context("stage link target");
                    }
                    return Ok(tmp);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e).context("stage link target"),
            }
        }
    }

    /// `hash-object [-w] --no-filters --stdin-paths` over `files` (absolute paths); one id per path. With `write`, the
    /// objects missing from both stores are written to that folder only.
    async fn hash_paths(&self, files: &[PathBuf], write: Option<&Path>) -> Result<Vec<String>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let mut feed = Vec::new();
        for f in files {
            let s = f
                .to_str()
                .ok_or_else(|| anyhow!("non-UTF-8 path {}", f.display()))?;
            stdin_path_line(s, &mut feed);
        }
        let mut cmd = self.git(false)?;
        cmd.arg("hash-object");
        if let Some(incoming) = write {
            let alternates = std::env::join_paths([&self.objects, &self.alternates])
                .context("object store paths")?;
            cmd.env("GIT_OBJECT_DIRECTORY", incoming)
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", alternates)
                .arg("-w");
        }
        cmd.args(["--no-filters", "--stdin-paths"]);
        let out = utf8(&run(cmd, Some(feed)).await?)?;
        let ids: Vec<String> = out.lines().map(str::to_owned).collect();
        if ids.len() != files.len() {
            bail!(
                "hash-object returned {} ids for {} paths",
                ids.len(),
                files.len()
            );
        }
        Ok(ids)
    }

    /// Take a snapshot of the scope: a tree id of the raw bytes, HEAD, and what was skipped.
    pub async fn snapshot(&self) -> Result<SnapshotOutcome, SnapshotError> {
        let mut st = self.state.lock().await;
        if let Some(reason) = st.disabled {
            return Err(SnapshotError::Disabled(reason));
        }
        let began = Instant::now();
        let pass_start = SystemTime::now();
        let first = !st.first_pass_done;
        if first {
            // A process's first pass starts from an empty private index and cache.
            st.stat.clear();
            let _ = std::fs::remove_file(self.dir.join("index"));
        }

        // 1. The only tree walk: tracked plus untracked-not-ignored, from the user's index, read only.
        let mut ls = self.git(false)?;
        ls.args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ])
        .arg(format!(":(top,literal){}", self.scope));
        // What git ignores now, folders collapsed: a window whose rules change leaves those paths unknown (R-11).
        let mut ign = self.git(false)?;
        ign.args([
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "--",
        ])
        .arg(format!(":(top,literal){}", self.scope));
        let ((listed_raw, listed_err), ignored_raw) =
            tokio::try_join!(run_full(ls, None), run(ign, None))?;
        let mut listed: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        let mut skipped: Vec<(String, SkipReason)> = Vec::new();
        // A folder git could not open hides what is in it: unknown, never absent.
        for line in String::from_utf8_lossy(&listed_err).lines() {
            if let Some((dir, _)) = line
                .strip_prefix("warning: could not open directory '")
                .and_then(|r| r.rsplit_once("': "))
            {
                skipped.push((dir.trim_end_matches('/').to_owned(), SkipReason::Unknown));
            }
        }
        for f in nul_fields(&listed_raw) {
            let Ok(p) = std::str::from_utf8(f) else {
                // Cannot be saved or named exactly: reported, lossily, as unknown.
                let lossy = String::from_utf8_lossy(f);
                skipped.push((lossy.trim_end_matches('/').to_owned(), SkipReason::Unknown));
                continue;
            };
            if !seen.insert(p.to_owned()) {
                continue; // unmerged stages list a path more than once
            }
            if let Some(dir) = p.strip_suffix('/') {
                if on(knob::NESTED_REPO) {
                    skipped.push((dir.to_owned(), SkipReason::NestedRepo));
                }
            } else if is_secret_or_excluded(p) {
                skipped.push((p.to_owned(), SkipReason::SecretName));
            } else {
                listed.push(p.to_owned());
            }
        }

        // 2. Stat check.
        let root = self.repo_root.clone();
        let paths = listed;
        let (paths, stats) = tokio::task::spawn_blocking(move || {
            let stats = stat_all(&root, &paths);
            (paths, stats)
        })
        .await
        .map_err(|e| anyhow!("stat pass: {e}"))?;
        let mut keep: HashSet<String> = HashSet::new();
        let mut to_hash: Vec<(String, Kind, StatKey)> = Vec::new();
        let mut folders: Vec<String> = Vec::new();
        for (p, s) in paths.into_iter().zip(stats) {
            let Ok(s) = s else {
                // R-23: a link or non-folder on the way, or any error: unknown, never absent.
                skipped.push((p, SkipReason::Unknown));
                continue;
            };
            let Some((kind, key)) = s else { continue }; // ENOENT on the no-follow walk: positively absent
            match kind {
                Kind::Dir => {
                    folders.push(p);
                    continue;
                }
                // A fifo, socket or device: nothing to save, and not absent.
                Kind::Other => {
                    if on(knob::SPECIAL_FILE) {
                        skipped.push((p, SkipReason::Unknown));
                    }
                    continue;
                }
                Kind::File { .. } if key.size > MAX_FILE_BYTES => {
                    skipped.push((p, SkipReason::TooLarge));
                    continue;
                }
                _ => {}
            }
            let fresh = st
                .stat
                .get(&p)
                .is_some_and(|c| c.key == key && key.mtime < c.pass_start);
            if fresh {
                keep.insert(p);
            } else {
                to_hash.push((p, kind, key));
            }
        }

        // A folder at a listed path is a submodule (it holds a `.git`, or the index has a gitlink there: git lists nothing
        // below a gitlink, with or without its `.git`), or a file that became a folder, whose files git lists on their
        // own. The index is asked only in a pass that met such a folder.
        if !folders.is_empty() {
            let gitlinks = if on(knob::GITLINK) {
                self.gitlinks(&folders).await?
            } else {
                HashSet::new()
            };
            for p in folders {
                if gitlinks.contains(&p) || self.repo_root.join(&p).join(".git").exists() {
                    skipped.push((p, SkipReason::Submodule));
                }
            }
        }

        // `filter` paths stay unsaved, and their filter program never runs (git-lfs, git-crypt plaintext).
        let regular: Vec<&str> = to_hash
            .iter()
            .filter(|(_, k, _)| matches!(k, Kind::File { .. }))
            .map(|(p, _, _)| p.as_str())
            .collect();
        let filtered = self.filtered(&regular).await?;

        let mut work: Vec<(String, Kind, StatKey)> = Vec::new();
        for (p, kind, key) in to_hash {
            if filtered.contains(&p) {
                skipped.push((p, SkipReason::Filtered));
            } else if !first && work.len() >= MAX_WARM_PATHS {
                skipped.push((p, SkipReason::OverPathCap));
            } else {
                work.push((p, kind, key));
            }
        }

        // 3. Hash raw bytes; a link hashes its target, through a temp file (`--stdin-paths` follows links).
        // The byte cap counts objects newly written, so ids come first, then only objects in neither store are written:
        // a file git does not convert is already in the user's store and costs nothing.
        #[cfg(test)]
        if let Some(hook) = BEFORE_HASH
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            hook();
        }
        let mut files = Vec::with_capacity(work.len());
        let mut temps = Vec::new();
        for (p, kind, _) in &work {
            let abs = self.repo_root.join(p);
            if *kind == Kind::Link {
                let tmp = self.stage(&mut st, &link_target_bytes(&abs).context("read link")?)?;
                files.push(tmp.clone());
                temps.push(tmp);
            } else {
                files.push(abs);
            }
        }
        st.temp_seq += 1;
        let incoming = Incoming::new(self.dir.join(format!(
            "incoming-{}-{}",
            std::process::id(),
            st.temp_seq
        )))?;
        let hashed = self
            .hash_and_write(&mut work, &files, &mut skipped, &incoming.0)
            .await;
        for t in &temps {
            let _ = std::fs::remove_file(t);
        }
        // On any error from here until the objects are kept, `incoming` goes with every object this pass created.
        let ids = hashed?;

        // R-11(c): a path whose lstat moved while it was read may have been read through a swapped link. It is
        // unknown, and an object this pass created only for it leaves with `incoming`; an object that was already in
        // either store is never removed (R-23).
        let (root, wpaths) = (
            self.repo_root.clone(),
            work.iter().map(|(p, _, _)| p.clone()).collect::<Vec<_>>(),
        );
        let again = tokio::task::spawn_blocking(move || stat_all(&root, &wpaths))
            .await
            .map_err(|e| anyhow!("stat pass: {e}"))?;
        let (mut kept_work, mut kept_ids) = (Vec::new(), Vec::new());
        for (((p, kind, key), id), now) in work.into_iter().zip(ids).zip(again) {
            let same = matches!(now, Ok(Some((k, n))) if k == kind
                && (n.dev, n.ino, n.size, n.mtime, n.ctime)
                    == (key.dev, key.ino, key.size, key.mtime, key.ctime));
            if same {
                kept_work.push((p, kind, key));
                kept_ids.push(id);
            } else {
                skipped.push((p, SkipReason::Unknown));
            }
        }
        for id in &kept_ids {
            incoming.keep(id, &self.objects)?;
        }
        drop(incoming);
        let (work, ids) = (kept_work, kept_ids);

        // 4. Private index: removals first (a file that became a folder), then the hashed entries; then write-tree.
        let hashed_set: HashSet<&str> = work.iter().map(|(p, _, _)| p.as_str()).collect();
        let removed: Vec<String> = st
            .stat
            .keys()
            .filter(|p| !keep.contains(*p) && !hashed_set.contains(p.as_str()))
            .cloned()
            .collect();
        if !removed.is_empty() {
            let mut feed = Vec::new();
            for p in &removed {
                feed.extend_from_slice(p.as_bytes());
                feed.push(0);
            }
            let mut cmd = self.git(true)?;
            cmd.args(["update-index", "--force-remove", "-z", "--stdin"]);
            run(cmd, Some(feed)).await?;
            for p in &removed {
                st.stat.remove(p);
            }
        }
        if !work.is_empty() {
            let mut feed = Vec::new();
            for ((p, kind, _), id) in work.iter().zip(&ids) {
                let mode = git_mode(*kind);
                feed.extend_from_slice(format!("{mode:o} {id}\t{p}").as_bytes());
                feed.push(0);
            }
            let mut cmd = self.git(true)?;
            cmd.args(["update-index", "-z", "--replace", "--index-info"]);
            run(cmd, Some(feed)).await?;
        }
        let mut wt = self.git(true)?;
        wt.arg("write-tree");
        let tree = utf8(&run(wt, None).await?)?.trim().to_owned();

        // 5. HEAD.
        let mut rp = self.git(false)?;
        rp.args(["rev-parse", "-q", "--verify", "HEAD"]);
        let head = run(rp, None)
            .await
            .ok()
            .and_then(|o| String::from_utf8(o).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        for (p, _, key) in work {
            st.stat.insert(p, Cached { key, pass_start });
        }
        st.first_pass_done = true;

        // Guards: a slow warm pass twice, or a full store, turn snapshots off for the session.
        if !first && began.elapsed() > SLOW_SNAPSHOT {
            st.slow_strikes += 1;
            if st.slow_strikes >= 2 {
                st.disabled = Some(DisabledReason::Slow);
            }
        }
        if dir_size(&self.objects) > MAX_STORE_BYTES {
            st.disabled = Some(DisabledReason::StoreFull);
        }

        // R-11(d): each path this pass cannot vouch for, with its lstat (metadata only; nothing is read).
        let (root, skip_paths) = (
            self.repo_root.clone(),
            skipped.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>(),
        );
        let stamps = tokio::task::spawn_blocking(move || {
            stat_all(&root, &skip_paths)
                .into_iter()
                .map(|s| s.ok().flatten().map(|(_, k)| k))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| anyhow!("stat pass: {e}"))?;
        let mut unknown = BTreeMap::new();
        for ((p, reason), stamp) in skipped.iter().zip(stamps) {
            if let Some(sp) = self.unknown_session_path(p) {
                unknown.entry(sp).or_insert((*reason, stamp));
            }
        }
        if on(knob::IGNORED) {
            // Each ignored entry's lstat type only (Fable R3 M3): a folder or file swapped for a link differs between
            // the passes, while an ignored folder whose contents churn (build output) does not.
            let ignored: Vec<String> = nul_fields(&ignored_raw)
                .map(|f| String::from_utf8_lossy(f).trim_end_matches('/').to_owned())
                .collect();
            let root = self.repo_root.clone();
            let walk = ignored.clone();
            let kinds = tokio::task::spawn_blocking(move || stat_all(&root, &walk))
                .await
                .map_err(|e| anyhow!("stat pass: {e}"))?;
            for (p, seen) in ignored.iter().zip(kinds) {
                if let Some(sp) = self.unknown_session_path(p) {
                    let stamp = seen.ok().flatten().map(|(kind, _)| type_stamp(kind));
                    unknown.entry(sp).or_insert((SkipReason::Unknown, stamp));
                }
            }
        }

        let mut skipped: Vec<SkippedPath> = skipped
            .into_iter()
            .filter_map(|(p, reason)| {
                self.unknown_session_path(&p).map(|path| SkippedPath {
                    path,
                    reason,
                    end_only: false,
                })
            })
            .collect();
        skipped.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(SnapshotOutcome {
            tree,
            head,
            skipped,
            unknown,
        })
    }

    /// Ids of `files` (one per `work` entry); writes the objects in neither store to `incoming`, up to
    /// [`MAX_NEW_BYTES`]. An entry past the cap leaves `work` (and `files`' order with it) and is skipped as
    /// `OverByteCap`.
    async fn hash_and_write(
        &self,
        work: &mut Vec<(String, Kind, StatKey)>,
        files: &[PathBuf],
        skipped: &mut Vec<(String, SkipReason)>,
        incoming: &Path,
    ) -> Result<Vec<String>> {
        let mut ids = self.hash_paths(files, None).await?;
        let missing = self.missing_objects(ids.iter().map(String::as_str)).await?;
        let mut written = 0u64;
        let mut keep = Vec::with_capacity(work.len());
        let mut to_write = Vec::new();
        for (i, (_, _, key)) in work.iter().enumerate() {
            if !missing.contains(&ids[i]) {
                keep.push(true);
            } else if written + key.size > MAX_NEW_BYTES {
                keep.push(false);
            } else {
                written += key.size;
                keep.push(true);
                to_write.push(i);
            }
        }
        let write_files: Vec<PathBuf> = to_write.iter().map(|&i| files[i].clone()).collect();
        #[cfg(test)]
        if let Some(hook) = BEFORE_WRITE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            hook();
        }
        // The written id wins: the file may have changed since it was first hashed.
        for (i, id) in to_write
            .iter()
            .zip(self.hash_paths(&write_files, Some(incoming)).await?)
        {
            ids[*i] = id;
        }
        let mut kept_ids = Vec::with_capacity(ids.len());
        let mut kept_work = Vec::with_capacity(work.len());
        for ((entry, id), keep) in work.drain(..).zip(ids).zip(keep) {
            if keep {
                kept_work.push(entry);
                kept_ids.push(id);
            } else {
                skipped.push((entry.0, SkipReason::OverByteCap));
            }
        }
        *work = kept_work;
        Ok(kept_ids)
    }

    /// The ids among `ids` that neither the private store nor the user's holds.
    pub async fn missing_objects<'a>(
        &self,
        ids: impl Iterator<Item = &'a str>,
    ) -> Result<HashSet<String>> {
        let mut feed = Vec::new();
        for id in ids {
            feed.extend_from_slice(id.as_bytes());
            feed.push(b'\n');
        }
        if feed.is_empty() {
            return Ok(HashSet::new());
        }
        let mut cmd = self.git(false)?;
        cmd.args(["cat-file", "--batch-check"]);
        Ok(utf8(&run(cmd, Some(feed)).await?)?
            .lines()
            .filter_map(|l| l.strip_suffix(" missing").map(str::to_owned))
            .collect())
    }

    /// The paths among `paths` (repo-relative) the user's index holds as gitlinks (mode 160000).
    async fn gitlinks(&self, paths: &[String]) -> Result<HashSet<String>> {
        let mut cmd = self.git(false)?;
        cmd.args(["ls-files", "-s", "-z", "--"])
            .args(paths.iter().map(|p| format!(":(top,literal){p}")));
        let out = run(cmd, None).await?;
        Ok(nul_fields(&out)
            .filter_map(|l| {
                let (meta, path) = std::str::from_utf8(l).ok()?.split_once('\t')?;
                meta.starts_with("160000 ").then(|| path.to_owned())
            })
            .collect())
    }

    /// Paths among `paths` (repo-relative) with a `filter` attribute.
    async fn filtered(&self, paths: &[&str]) -> Result<HashSet<String>> {
        if paths.is_empty() {
            return Ok(HashSet::new());
        }
        let mut feed = Vec::new();
        for p in paths {
            feed.extend_from_slice(p.as_bytes());
            feed.push(0);
        }
        let mut cmd = self.git(false)?;
        cmd.args(["check-attr", "-z", "--stdin", "filter"]);
        let out = run(cmd, Some(feed)).await?;
        let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
        Ok(fields
            .chunks(3)
            .filter(|c| c.len() == 3 && !matches!(c[2], b"unspecified" | b"unset" | b""))
            .filter_map(|c| std::str::from_utf8(c[0]).ok().map(str::to_owned))
            .collect())
    }

    /// The paths that differ between a window's start and end trees. A path whose start state is Unknown carries
    /// `unknown` and is never a restore target (R-23): one at or below a skipped path (`""` = the whole scope), and one
    /// absent from the start tree with a file or link of the start tree on its way (a link or non-folder component).
    pub async fn changed(&self, w: &ShellWindow) -> Result<Vec<Change>> {
        let end = w
            .end_tree
            .as_deref()
            .ok_or_else(|| anyhow!("the end of this window was not captured"))?;
        let mut cmd = self.git(false)?;
        cmd.args([
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
        ])
        .arg(&w.start_tree)
        .arg(end);
        let out = run(cmd, None).await?;
        let skip_of = window_skips(w);
        let mut fields = nul_fields(&out);
        let mut changes = Vec::new();
        while let (Some(meta), Some(path)) = (fields.next(), fields.next()) {
            let meta = utf8(meta)?;
            let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
            let [old_mode, new_mode, old_id, new_id, status] = parts[..] else {
                bail!("unexpected diff-tree line {meta:?}");
            };
            let side = |mode: &str, id: &str| -> Result<Option<(u32, String)>> {
                let mode = u32::from_str_radix(mode, 8)?;
                Ok((mode != 0).then(|| (mode, id.to_owned())))
            };
            let before = side(old_mode, old_id)?;
            let after = side(new_mode, new_id)?;
            let kind = match status.chars().next() {
                Some('A') => ChangeKind::Added,
                Some('D') => ChangeKind::Deleted,
                _ => ChangeKind::Modified,
            };
            let Some(path) = self.to_session_path(&utf8(path)?) else {
                continue;
            };
            let unknown = skip_of(&path);
            changes.push(Change {
                path,
                kind,
                before,
                after,
                unknown,
            });
        }
        // A path not in the start tree below a file or link the start tree holds: the walk to it met a non-folder.
        if on(knob::LINK_OR_NON_FOLDER) {
            let start_files: HashSet<String> = changes
                .iter()
                .filter(|c| c.before.is_some())
                .map(|c| c.path.clone())
                .collect();
            for c in changes.iter_mut().filter(|c| c.before.is_none()) {
                if c.path
                    .match_indices('/')
                    .any(|(i, _)| start_files.contains(&c.path[..i]))
                {
                    c.unknown.get_or_insert(SkipReason::Unknown);
                }
            }
        }
        Ok(changes)
    }

    /// Each session path's state now (R-23), by the no-follow walk from the repo root: a file or link (by its
    /// target) is `Present` with its git mode and raw-form blob id; ENOENT is `Absent`; a folder, a special file, a link or
    /// non-folder on the way, or any error is `Unknown`.
    pub async fn hash_current(&self, paths: &[String]) -> Result<Vec<PathState>> {
        let mut st = self.state.lock().await;
        let repo_paths: Vec<String> = paths.iter().map(|p| self.to_repo_path(p)).collect();
        let (root, walk_paths) = (self.repo_root.clone(), repo_paths.clone());
        let stats = tokio::task::spawn_blocking(move || stat_all(&root, &walk_paths))
            .await
            .map_err(|e| anyhow!("stat: {e}"))?;
        let mut files = Vec::new();
        let mut temps = Vec::new();
        let mut slots = Vec::with_capacity(paths.len());
        for (p, stat) in repo_paths.iter().zip(stats) {
            let abs = self.repo_root.join(p);
            match stat {
                Ok(Some((kind @ Kind::File { .. }, _))) => {
                    slots.push(Ok((git_mode(kind), files.len())));
                    files.push(abs);
                }
                Ok(Some((Kind::Link, _))) => {
                    let tmp = self.stage(&mut st, &link_target_bytes(&abs)?)?;
                    slots.push(Ok((git_mode(Kind::Link), files.len())));
                    files.push(tmp.clone());
                    temps.push(tmp);
                }
                Ok(None) => slots.push(Err(PathState::Absent)),
                _ => slots.push(Err(PathState::Unknown)),
            }
        }
        drop(st);
        let ids = self.hash_paths(&files, None).await;
        for t in &temps {
            let _ = std::fs::remove_file(t);
        }
        let ids = ids?;
        Ok(slots
            .into_iter()
            .map(|s| {
                s.map_or_else(
                    |state| state,
                    |(mode, i)| PathState::Present(mode, ids[i].clone()),
                )
            })
            .collect())
    }

    /// `(mode, blob)` of each session path in `tree`; `None` = not in it.
    pub async fn tree_entries(
        &self,
        tree: &str,
        paths: &[String],
    ) -> Result<Vec<Option<(u32, String)>>> {
        let entries = self.tree_blobs(tree).await?;
        Ok(paths
            .iter()
            .map(|p| entries.get(&self.to_repo_path(p)).cloned())
            .collect())
    }

    /// Every blob of `tree` by repo path.
    async fn tree_blobs(&self, tree: &str) -> Result<HashMap<String, (u32, String)>> {
        let mut ls = self.git(false)?;
        ls.args(["ls-tree", "-r", "-z", "--full-tree"]).arg(tree);
        let out = run(ls, None).await?;
        let mut entries = HashMap::new();
        for line in nul_fields(&out) {
            let line = utf8(line)?;
            let Some((meta, path)) = line.split_once('\t') else {
                continue;
            };
            let parts: Vec<&str> = meta.split(' ').collect();
            if let [mode, "blob", id] = parts[..] {
                entries.insert(
                    path.to_owned(),
                    (u32::from_str_radix(mode, 8)?, id.to_owned()),
                );
            }
        }
        Ok(entries)
    }

    /// Put each session path back as `tree` holds it: deletes first (absent from `tree`), then writes. Every create,
    /// rename and unlink is relative to no-follow folder handles walked from one repo-root handle, held for the whole
    /// restore, through every scope component. `window_start` is when the window of `tree` began: a file whose ctime
    /// (or birth time) is not later than it existed before the window and is never deleted (R-23, defence in depth).
    /// Each success carries what it left at the path (R-71 (2)): `Absent` for a delete, the written file's identity
    /// taken before its rename, `None` when that cannot be told (a link).
    pub async fn restore(
        &self,
        tree: &str,
        paths: &[String],
        window_start: DateTime<Utc>,
    ) -> Result<Vec<(String, Result<Option<FileIdentity>>)>> {
        self.stage_restore(tree, paths, window_start)
            .await?
            .commit(None)
            .await
    }

    /// [`Self::restore`] up to the renames (R-84 (1)): the deletes are done and every write is staged (its temp
    /// written beside its path), so what each will leave there can be saved before any of them replaces its path.
    pub async fn stage_restore(
        &self,
        tree: &str,
        paths: &[String],
        window_start: DateTime<Utc>,
    ) -> Result<StagedRestore> {
        let _st = self.state.lock().await;
        let entries = self.tree_blobs(tree).await?;

        // The saved copies that are gone (for example, pruned from the user's store by their gc).
        let missing = self
            .missing_objects(paths.iter().filter_map(|p| {
                entries
                    .get(&self.to_repo_path(p))
                    .map(|(_, id)| id.as_str())
            }))
            .await?;

        let mut results: Vec<Option<Result<Option<FileIdentity>>>> =
            paths.iter().map(|_| None).collect();
        let root = std::sync::Arc::new(confined::open(&self.repo_root)?);
        let mut folders = confined::Folders::new(root.clone());
        let mut staged = Vec::new();
        // Deletes first.
        let deletes: Vec<(usize, String)> = paths
            .iter()
            .enumerate()
            .filter(|(_, p)| !entries.contains_key(&self.to_repo_path(p)))
            .map(|(i, p)| (i, self.to_repo_path(p)))
            .collect();
        let root_d = root.clone();
        // Out of range reads as "everything is older": nothing is deleted.
        let not_before = on(knob::CTIME_GUARD).then(|| {
            window_start
                .timestamp_nanos_opt()
                .map_or(i128::MAX, i128::from)
        });
        let deleted = tokio::task::spawn_blocking(move || {
            deletes
                .into_iter()
                .map(|(i, p)| (i, confined::delete(&root_d, &p, not_before)))
                .collect::<Vec<_>>()
        })
        .await
        .map_err(|e| anyhow!("restore deletes: {e}"))?;
        for (i, r) in deleted {
            results[i] = Some(r.map(|()| Some(FileIdentity::deleted())));
        }
        // Then writes.
        for (i, p) in paths.iter().enumerate() {
            let Some((mode, id)) = entries.get(&self.to_repo_path(p)) else {
                continue;
            };
            if missing.contains(id) {
                results[i] = Some(Err(anyhow!("its saved copy is gone")));
                continue;
            }
            let mut cat = self.git(false)?;
            cat.args(["cat-file", "blob", id]);
            let bytes = match run(cat, None).await {
                Ok(b) => b,
                Err(e) => {
                    results[i] = Some(Err(e.context("its saved copy is unreadable")));
                    continue;
                }
            };
            let (p_w, mode) = (self.to_repo_path(p), *mode);
            let (back, r) = tokio::task::spawn_blocking(move || {
                let r = confined::stage(&mut folders, &p_w, mode, &bytes);
                (folders, r)
            })
            .await
            .map_err(|e| anyhow!("restore write: {e}"))?;
            folders = back;
            match r {
                Ok(s) => staged.push((i, s)),
                Err(e) => results[i] = Some(Err(e)),
            }
        }
        Ok(StagedRestore {
            paths: paths.to_vec(),
            results,
            staged,
            _folders: folders,
        })
    }
}

/// A restore with its deletes done and its writes staged, not yet renamed into place (R-84 (1)). Dropped uncommitted,
/// every temp is removed and nothing is written.
pub struct StagedRestore {
    paths: Vec<String>,
    results: Vec<Option<Result<Option<FileIdentity>>>>,
    staged: Vec<(usize, confined::Staged)>,
    /// Every folder on the way down stays held until the renames are done.
    _folders: confined::Folders,
}

impl StagedRestore {
    /// Each staged path (session path) and what its rename will leave there; a link's has none.
    pub fn identities(&self) -> Vec<(String, FileIdentity)> {
        self.staged
            .iter()
            .filter_map(|(i, s)| s.identity().map(|id| (self.paths[*i].clone(), id)))
            .collect()
    }

    /// Leave the staged write of session path `path` out: its temp is removed and the path fails with `why`.
    pub fn refuse(&mut self, path: &str, why: &'static str) {
        let Some(i) = self.paths.iter().position(|p| p == path) else {
            return;
        };
        if let Some(at) = self.staged.iter().position(|(j, _)| *j == i) {
            drop(self.staged.remove(at));
            self.results[i] = Some(Err(anyhow!(why)));
        }
    }

    /// Rename every staged file into place; with `refused`, remove every temp instead and fail its path with that
    /// reason. Each success carries what it left at the path.
    pub async fn commit(
        self,
        refused: Option<String>,
    ) -> Result<Vec<(String, Result<Option<FileIdentity>>)>> {
        let StagedRestore {
            paths,
            mut results,
            staged,
            _folders: folders,
        } = self;
        let placed = tokio::task::spawn_blocking(move || {
            let placed = staged
                .into_iter()
                .map(|(i, s)| match &refused {
                    Some(why) => (i, Err(anyhow!("{why}"))),
                    None => (i, s.place()),
                })
                .collect::<Vec<_>>();
            drop(folders);
            placed
        })
        .await
        .map_err(|e| anyhow!("restore write: {e}"))?;
        for (i, r) in placed {
            results[i] = Some(r);
        }
        Ok(paths
            .into_iter()
            .zip(results)
            .map(|(p, r)| (p, r.unwrap_or(Ok(None))))
            .collect())
    }
}

/// A stamp that records only an entry's type (an ignored entry's, R-11(d)).
fn type_stamp(kind: Kind) -> StatKey {
    StatKey {
        dev: 0,
        size: 0,
        mtime: SystemTime::UNIX_EPOCH,
        ctime: 0,
        ino: 0,
        mode: match kind {
            Kind::File { .. } => 1,
            Kind::Link => 2,
            Kind::Dir => 3,
            Kind::Other => 4,
        },
    }
}

fn git_mode(kind: Kind) -> u32 {
    match kind {
        Kind::Link => 0o120000,
        Kind::File { exec: true } => 0o100755,
        _ => 0o100644,
    }
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map_or(0, |m| m.len()),
            Err(_) => 0,
        })
        .sum()
}

/// Restore's file operations, relative to folder handles held from the scope root down.
mod confined {
    use super::FileIdentity;
    use anyhow::{Result, anyhow, bail};
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::path::{Component, Path};
    use std::sync::Arc;

    const LINKED_FOLDER: &str = "a folder in its path is a link";

    /// A fresh number for each temp name: a whole restore's temps sit side by side until their renames (R-84 (1)).
    fn next_temp() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }
    use super::{BEFORE_WINDOW, NOW_A_FOLDER};

    #[cfg(test)]
    pub(crate) static AFTER_PARENT_OPEN: std::sync::Mutex<Option<Box<dyn Fn() + Send>>> =
        std::sync::Mutex::new(None);

    fn after_parent_open() {
        #[cfg(test)]
        if let Some(hook) = AFTER_PARENT_OPEN
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            hook();
        }
    }

    /// The session path's parent components and file name; refuses anything but plain names.
    fn split(rel: &str) -> Result<(Vec<&std::ffi::OsStr>, &std::ffi::OsStr)> {
        let mut names = Vec::new();
        for c in Path::new(rel).components() {
            match c {
                Component::Normal(n) => names.push(n),
                _ => bail!("not a plain relative path"),
            }
        }
        let name = names.pop().ok_or_else(|| anyhow!("empty path"))?;
        Ok((names, name))
    }

    #[cfg(unix)]
    mod imp {
        use super::{BEFORE_WINDOW, FileIdentity, LINKED_FOLDER, NOW_A_FOLDER};
        use anyhow::{Context, Result, anyhow, bail};
        use std::ffi::{CString, OsStr};
        use std::io::Write as _;
        use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
        use std::os::unix::ffi::OsStrExt as _;
        use std::path::Path;

        pub(crate) struct Dir(OwnedFd);

        fn cstr(name: &OsStr) -> Result<CString> {
            CString::new(name.as_bytes()).map_err(|_| anyhow!("a name holds a NUL byte"))
        }

        const DIR_FLAGS: i32 =
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

        pub(super) fn open_root(root: &Path) -> Result<Dir> {
            let c = CString::new(root.as_os_str().as_bytes())?;
            // SAFETY: a valid NUL-terminated path; the flags never create.
            let fd = unsafe { libc::open(c.as_ptr(), DIR_FLAGS) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error()).context("open the workspace folder");
            }
            // SAFETY: a nonnegative `open` result is one owned fd.
            Ok(Dir(unsafe { OwnedFd::from_raw_fd(fd) }))
        }

        fn is_link(dir: &Dir, name: &CString) -> bool {
            // SAFETY: zeroed `stat` is a valid out-buffer; fd and name are valid.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::fstatat(
                    dir.0.as_raw_fd(),
                    name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            r == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFLNK
        }

        /// `Ok(None)`: the child does not exist and `create` is false.
        pub(super) fn child(dir: &Dir, name: &OsStr, create: bool) -> Result<Option<Dir>> {
            let c = cstr(name)?;
            for attempt in 0..2 {
                // SAFETY: valid fd and NUL-terminated name; the flags never create.
                let fd = unsafe { libc::openat(dir.0.as_raw_fd(), c.as_ptr(), DIR_FLAGS) };
                if fd >= 0 {
                    // SAFETY: a nonnegative `openat` result is one owned fd.
                    return Ok(Some(Dir(unsafe { OwnedFd::from_raw_fd(fd) })));
                }
                let err = std::io::Error::last_os_error();
                match err.raw_os_error() {
                    Some(libc::ENOENT) if create && attempt == 0 => {
                        // SAFETY: valid fd and name.
                        let r = unsafe { libc::mkdirat(dir.0.as_raw_fd(), c.as_ptr(), 0o755) };
                        if r != 0 {
                            let e = std::io::Error::last_os_error();
                            if e.raw_os_error() != Some(libc::EEXIST) {
                                return Err(e).context("create a folder");
                            }
                        }
                    }
                    Some(libc::ENOENT) => return Ok(None),
                    Some(libc::ELOOP | libc::ENOTDIR) if is_link(dir, &c) => bail!(LINKED_FOLDER),
                    _ => return Err(err).context("open a folder"),
                }
            }
            bail!("a folder could not be created")
        }

        /// The earlier of the entry's ctime and birth time (ns since the epoch), not following a link; `None` = gone.
        fn born(dir: &Dir, name: &CString) -> std::io::Result<Option<i128>> {
            let ns = |sec: i64, nsec: i64| i128::from(sec) * 1_000_000_000 + i128::from(nsec);
            #[cfg(all(target_os = "linux", target_env = "gnu"))]
            {
                // SAFETY: zeroed `statx` is a valid out-buffer; fd and name are valid.
                let mut sx: libc::statx = unsafe { std::mem::zeroed() };
                let r = unsafe {
                    libc::statx(
                        dir.0.as_raw_fd(),
                        name.as_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                        libc::STATX_CTIME | libc::STATX_BTIME,
                        &mut sx,
                    )
                };
                if r == 0 {
                    let ctime = ns(sx.stx_ctime.tv_sec, i64::from(sx.stx_ctime.tv_nsec));
                    return Ok(Some(if sx.stx_mask & libc::STATX_BTIME != 0 {
                        ctime.min(ns(sx.stx_btime.tv_sec, i64::from(sx.stx_btime.tv_nsec)))
                    } else {
                        ctime
                    }));
                }
                let e = std::io::Error::last_os_error();
                match e.raw_os_error() {
                    Some(libc::ENOENT) => return Ok(None),
                    // No statx here (old kernel, or a sandbox that refuses it): fstatat below.
                    Some(libc::ENOSYS | libc::EPERM) => {}
                    _ => return Err(e),
                }
            }
            // SAFETY: zeroed `stat` is a valid out-buffer; fd and name are valid.
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let r = unsafe {
                libc::fstatat(
                    dir.0.as_raw_fd(),
                    name.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if r != 0 {
                let e = std::io::Error::last_os_error();
                return if e.raw_os_error() == Some(libc::ENOENT) {
                    Ok(None)
                } else {
                    Err(e)
                };
            }
            #[allow(
                clippy::unnecessary_cast,
                reason = "time_t and c_long widths differ by platform"
            )]
            let ctime = ns(st.st_ctime as i64, st.st_ctime_nsec as i64);
            // Birth time wherever libc exposes it (statx above on gnu Linux; musl and Android stay on ctime).
            #[cfg(any(target_vendor = "apple", target_os = "freebsd", target_os = "openbsd"))]
            #[allow(
                clippy::unnecessary_cast,
                reason = "time_t and c_long widths differ by platform"
            )]
            let ctime = ctime.min(ns(st.st_birthtime as i64, st.st_birthtime_nsec as i64));
            Ok(Some(ctime))
        }

        pub(super) fn unlink(dir: &Dir, name: &OsStr, not_before: Option<i128>) -> Result<()> {
            let c = cstr(name)?;
            if let Some(limit) = not_before {
                match born(dir, &c) {
                    Ok(None) => return Ok(()),
                    Ok(Some(t)) if t > limit => {}
                    Ok(Some(_)) => bail!(BEFORE_WINDOW),
                    Err(e) => return Err(e).context("check the file before deleting it"),
                }
            }
            // SAFETY: valid fd and name; flag 0 removes a non-directory (a link itself, never its target).
            if unsafe { libc::unlinkat(dir.0.as_raw_fd(), c.as_ptr(), 0) } != 0 {
                let e = std::io::Error::last_os_error();
                if e.raw_os_error() != Some(libc::ENOENT) {
                    return Err(e).context("delete");
                }
            }
            Ok(())
        }

        /// A restore write's temp in its folder, written and not yet renamed (R-84 (1)).
        pub(crate) struct Temp {
            name: CString,
            pub(super) identity: Option<FileIdentity>,
        }

        pub(super) fn stage(dir: &Dir, mode: u32, bytes: &[u8]) -> Result<Temp> {
            let fd = dir.0.as_raw_fd();
            let link_target = (mode == 0o120000)
                .then(|| CString::new(bytes.to_vec()))
                .transpose()
                .map_err(|_| anyhow!("a link target holds a NUL byte"))?;
            // A fresh name, made exclusively (O_EXCL, or symlinkat's EEXIST): an entry already there is not ours and
            // is never touched; only the temp made here is ever removed.
            let mut attempt = 0;
            let (tmp, file) = loop {
                let tmp = cstr(OsStr::new(&format!(
                    ".fuigo-rewind-{}-{}.tmp",
                    std::process::id(),
                    super::next_temp()
                )))?;
                let made = match &link_target {
                    // SAFETY: valid NUL-terminated strings and fd.
                    Some(t) => match unsafe { libc::symlinkat(t.as_ptr(), fd, tmp.as_ptr()) } {
                        0 => Ok(None),
                        _ => Err(std::io::Error::last_os_error()),
                    },
                    None => {
                        // SAFETY: valid fd and name; O_EXCL|O_NOFOLLOW never reuses or follows an existing entry.
                        let f = unsafe {
                            libc::openat(
                                fd,
                                tmp.as_ptr(),
                                libc::O_WRONLY
                                    | libc::O_CREAT
                                    | libc::O_EXCL
                                    | libc::O_NOFOLLOW
                                    | libc::O_CLOEXEC,
                                0o600 as libc::c_uint,
                            )
                        };
                        if f < 0 {
                            Err(std::io::Error::last_os_error())
                        } else {
                            // SAFETY: a nonnegative `openat` result is one owned fd.
                            Ok(Some(unsafe { std::fs::File::from_raw_fd(f) }))
                        }
                    }
                };
                match made {
                    Ok(file) => break (tmp, file),
                    Err(e) if e.raw_os_error() == Some(libc::EEXIST) && attempt < 63 => {
                        attempt += 1
                    }
                    Err(e) => return Err(e).context("create the temp file"),
                }
            };
            // R-71 (2): what the rename puts at the path, taken from the temp itself; `None` for a link.
            let mut identity = None;
            if let Some(mut file) = file {
                let perm = if mode == 0o100755 { 0o755 } else { 0o644 };
                let written = file.write_all(bytes).and_then(|()| {
                    // SAFETY: a valid open fd.
                    if unsafe { libc::fchmod(file.as_raw_fd(), perm) } != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
                if let Err(e) = written {
                    // SAFETY: valid fd and name.
                    unsafe { libc::unlinkat(fd, tmp.as_ptr(), 0) };
                    return Err(e).context("write the file");
                }
                identity = file.metadata().ok().map(|m| {
                    use std::os::unix::fs::MetadataExt as _;
                    FileIdentity::Object {
                        dev: m.dev(),
                        ino: m.ino(),
                        link: false,
                    }
                });
            }
            Ok(Temp {
                name: tmp,
                identity,
            })
        }

        /// Remove a staged temp that is not placed.
        pub(super) fn discard(dir: &Dir, temp: &Temp) {
            // SAFETY: valid fd and name.
            unsafe { libc::unlinkat(dir.0.as_raw_fd(), temp.name.as_ptr(), 0) };
        }

        pub(super) fn place(dir: &Dir, temp: &Temp, name: &OsStr) -> Result<Option<FileIdentity>> {
            let (fd, tmp) = (dir.0.as_raw_fd(), &temp.name);
            let target = cstr(name)?;
            let rename = || {
                // SAFETY: valid fds and names; renaming over a link replaces the link, never its target.
                if unsafe { libc::renameat(fd, tmp.as_ptr(), fd, target.as_ptr()) } == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            };
            let mut placed = rename();
            // A file that became a folder, emptied by the deletes: remove the empty folder and retry once. A folder
            // that still holds files stays, and the file fails.
            if placed.as_ref().is_err_and(|e| e.raw_os_error() == Some(libc::EISDIR))
                // SAFETY: valid fd and name; AT_REMOVEDIR removes only an empty directory, never a link.
                && unsafe { libc::unlinkat(fd, target.as_ptr(), libc::AT_REMOVEDIR) } == 0
            {
                placed = rename();
            }
            // A temp left by a failure is removed by its `Staged`.
            if let Err(e) = placed {
                if e.raw_os_error() == Some(libc::EISDIR) {
                    bail!(NOW_A_FOLDER);
                }
                return Err(e).context("put the file in place");
            }
            Ok(temp.identity)
        }
    }

    #[cfg(windows)]
    mod imp {
        //! No `openat` here: every ancestor is held open without `FILE_SHARE_DELETE`, so Windows refuses to rename or
        //! delete it while restore runs, and a reparse point (link or junction) is refused.
        use super::{BEFORE_WINDOW, FileIdentity, LINKED_FOLDER, NOW_A_FOLDER};
        use anyhow::{Context, Result, anyhow, bail};
        use std::ffi::OsStr;
        use std::fs::{File, OpenOptions};
        use std::io::Write as _;
        use std::os::windows::fs::{FileTypeExt as _, MetadataExt as _, OpenOptionsExt as _};
        use std::path::{Path, PathBuf};

        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;

        pub(crate) struct Dir {
            path: PathBuf,
            _held: File,
        }

        fn hold(path: &Path) -> std::io::Result<File> {
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)
        }

        fn pinned(path: PathBuf) -> Result<Dir> {
            let held = hold(&path).context("open a folder")?;
            let meta = held.metadata()?;
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                bail!(LINKED_FOLDER);
            }
            if !meta.is_dir() {
                bail!("a folder in its path is not a folder");
            }
            Ok(Dir { path, _held: held })
        }

        pub(super) fn open_root(root: &Path) -> Result<Dir> {
            pinned(root.to_path_buf())
        }

        pub(super) fn child(dir: &Dir, name: &OsStr, create: bool) -> Result<Option<Dir>> {
            let path = dir.path.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(_) => pinned(path).map(Some),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && create => {
                    std::fs::create_dir(&path).context("create a folder")?;
                    pinned(path).map(Some)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).context("open a folder"),
            }
        }

        pub(super) fn unlink(dir: &Dir, name: &OsStr, not_before: Option<i128>) -> Result<()> {
            let path = dir.path.join(name);
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e).context("delete"),
            };
            if let Some(limit) = not_before {
                let born = meta
                    .created()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(i128::MIN, |d| d.as_nanos() as i128);
                if born <= limit {
                    bail!(BEFORE_WINDOW);
                }
            }
            // A directory link or junction is removed as a directory entry, never followed (`is_dir` is false for any
            // link, so it cannot tell one apart).
            if meta.file_type().is_symlink_dir() {
                std::fs::remove_dir(&path).context("delete")
            } else {
                std::fs::remove_file(&path).context("delete")
            }
        }

        /// A restore write's temp in its folder, written and not yet renamed (R-84 (1)).
        pub(crate) struct Temp {
            path: PathBuf,
            /// Windows stays at 1.0.50 behaviour (R-55): no identity.
            pub(super) identity: Option<FileIdentity>,
        }

        pub(super) fn stage(dir: &Dir, mode: u32, bytes: &[u8]) -> Result<Temp> {
            let link_target = (mode == 0o120000)
                .then(|| String::from_utf8(bytes.to_vec()))
                .transpose()
                .map_err(|_| anyhow!("a link target is not UTF-8"))?;
            // A fresh name, made exclusively: an entry already there is not ours and is never touched.
            let mut attempt = 0;
            let (tmp, file) = loop {
                let tmp = dir.path.join(format!(
                    ".fuigo-rewind-{}-{}.tmp",
                    std::process::id(),
                    super::next_temp()
                ));
                let made = match &link_target {
                    // Git stores no link kind; like Git for Windows, a target that is a folder gets a directory link.
                    Some(t) if dir.path.join(t).is_dir() => {
                        std::os::windows::fs::symlink_dir(t, &tmp).map(|()| None)
                    }
                    Some(t) => std::os::windows::fs::symlink_file(t, &tmp).map(|()| None),
                    None => OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                        .open(&tmp)
                        .map(Some),
                };
                match made {
                    Ok(file) => break (tmp, file),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 63 => {
                        attempt += 1
                    }
                    Err(e) => return Err(e).context("create the temp file"),
                }
            };
            if let Some(mut f) = file
                && let Err(e) = f.write_all(bytes)
            {
                drop(f);
                let _ = std::fs::remove_file(&tmp);
                return Err(e).context("write the file");
            }
            Ok(Temp {
                path: tmp,
                identity: None,
            })
        }

        /// Remove a staged temp that is not placed.
        pub(super) fn discard(_dir: &Dir, temp: &Temp) {
            if std::fs::symlink_metadata(&temp.path).is_ok_and(|m| m.file_type().is_symlink_dir()) {
                let _ = std::fs::remove_dir(&temp.path);
            } else {
                let _ = std::fs::remove_file(&temp.path);
            }
        }

        /// A temp left by a failure is removed by its `Staged`.
        pub(super) fn place(dir: &Dir, temp: &Temp, name: &OsStr) -> Result<Option<FileIdentity>> {
            let dest = dir.path.join(name);
            // A file that became a folder, emptied by the deletes: remove_dir removes only an empty folder.
            if std::fs::symlink_metadata(&dest)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                && std::fs::remove_dir(&dest).is_err()
            {
                bail!(NOW_A_FOLDER);
            }
            // MoveFileExW cannot replace a directory link or junction: remove the link itself (never its target) first.
            if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink_dir()) {
                std::fs::remove_dir(&dest).context("put the file in place")?;
            }
            // MoveFileExW(REPLACE_EXISTING): replaces a file link instead of following it.
            std::fs::rename(&temp.path, dest)
                .map(|()| temp.identity)
                .map_err(|e| anyhow!(e).context("put the file in place"))
        }
    }

    /// The no-follow handle of the repo root that a whole restore walks from.
    pub(super) fn open(repo_root: &Path) -> Result<imp::Dir> {
        imp::open_root(repo_root)
    }

    /// The folder handles from `root` down to a path's parent, every one held (creating missing folders when
    /// `create`); empty when the parent is `root`.
    fn parent(
        root: &imp::Dir,
        parents: &[&std::ffi::OsStr],
        create: bool,
    ) -> Result<Option<Vec<imp::Dir>>> {
        let mut chain: Vec<imp::Dir> = Vec::new();
        for name in parents {
            match imp::child(chain.last().unwrap_or(root), name, create)? {
                Some(d) => chain.push(d),
                None => return Ok(None),
            }
        }
        after_parent_open();
        Ok(Some(chain))
    }

    /// Remove the file or link at repo path `rel` (a missing one is already gone). With `not_before` (ns since the
    /// epoch), one whose ctime or birth time is not later stays: it existed before the window.
    pub(super) fn delete(root: &imp::Dir, rel: &str, not_before: Option<i128>) -> Result<()> {
        let (parents, name) = split(rel)?;
        match parent(root, &parents, false)? {
            Some(chain) => imp::unlink(chain.last().unwrap_or(root), name, not_before),
            None => Ok(()),
        }
    }

    /// The folder handles a whole staged restore holds, from the root down, one per folder (R-84 (1)).
    pub(super) struct Folders {
        root: Arc<imp::Dir>,
        held: HashMap<Vec<OsString>, Arc<imp::Dir>>,
    }

    impl Folders {
        pub(super) fn new(root: Arc<imp::Dir>) -> Folders {
            Folders {
                root,
                held: HashMap::new(),
            }
        }

        /// The held handle of the folder `parents` names, each folder on the way opened once (created if missing).
        fn parent(&mut self, parents: &[&OsStr]) -> Result<Arc<imp::Dir>> {
            let mut dir = self.root.clone();
            for k in 1..=parents.len() {
                let key: Vec<OsString> = parents[..k].iter().map(|n| n.to_os_string()).collect();
                dir = match self.held.get(&key) {
                    Some(d) => d.clone(),
                    None => {
                        let d = Arc::new(
                            imp::child(&dir, parents[k - 1], true)?
                                .ok_or_else(|| anyhow!("a folder could not be created"))?,
                        );
                        self.held.insert(key, d.clone());
                        d
                    }
                };
            }
            after_parent_open();
            Ok(dir)
        }
    }

    /// A restore write staged in its held folder, not yet renamed into place (R-84 (1)). Dropped unplaced, its temp is
    /// removed.
    pub(super) struct Staged {
        dir: Arc<imp::Dir>,
        name: OsString,
        temp: Option<imp::Temp>,
    }

    impl Staged {
        fn dir(&self) -> &imp::Dir {
            &self.dir
        }

        /// What the rename will put at the path, taken from the temp (R-71 (2)); `None` for a link.
        pub(super) fn identity(&self) -> Option<FileIdentity> {
            self.temp.as_ref().and_then(|t| t.identity)
        }

        pub(super) fn place(mut self) -> Result<Option<FileIdentity>> {
            let temp = self
                .temp
                .as_ref()
                .ok_or_else(|| anyhow!("already placed"))?;
            let placed = imp::place(self.dir(), temp, &self.name);
            if placed.is_ok() {
                self.temp = None;
            }
            placed
        }
    }

    impl Drop for Staged {
        fn drop(&mut self) {
            if let Some(temp) = self.temp.take() {
                imp::discard(self.dir(), &temp);
            }
        }
    }

    /// Stage `bytes` for repo path `rel` with git `mode` (100644, 100755, or 120000 for a link whose target is
    /// `bytes`): the temp is written in the path's folder, held from the root down in `folders`.
    pub(super) fn stage(
        folders: &mut Folders,
        rel: &str,
        mode: u32,
        bytes: &[u8],
    ) -> Result<Staged> {
        let (parents, name) = split(rel)?;
        let dir = folders.parent(&parents)?;
        let temp = imp::stage(&dir, mode, bytes)?;
        Ok(Staged {
            dir,
            name: name.to_owned(),
            temp: Some(temp),
        })
    }
}

#[cfg(test)]
#[path = "shell_snapshot_tests.rs"]
mod tests;
