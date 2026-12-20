//! Tracks undiscovered AGENTS.md files during a session.
//!
//! When the agent accesses files outside the initial CWD→root discovery
//! chain, this tracker walks up from the target path to the git root,
//! checking each directory for AGENTS.md files. Newly discovered files
//! are reported once per session (or once per compaction cycle) as
//! path-only reminders — the agent decides whether to read them.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ignore::gitignore::Gitignore;

use crate::types::compat::CompatConfig;
use crate::types::rule_kind::{ParsedRule, RuleKind, file_globs_match, parse_rule};
use crate::util::read_deny::ReadDenyFilter;

/// Filenames (and relative paths) recognized as project instruction files.
///
/// The runtime list is produced by `CompatConfig::agent_filenames()`; this
/// constant is retained only as the all-on reference that the pinning test
/// `compat_default_matches_legacy_constants` asserts parity against.
#[cfg(test)]
pub(crate) const AGENT_FILENAMES: &[&str] = &[
    "Agents.md",
    "Claude.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    "AGENT.md",
    "AGENTS.md",
    ".claude/CLAUDE.md",
    ".claude/CLAUDE.local.md",
];

/// Subdirectories to scan for `*.md` rules files.
///
/// The runtime list is produced by `CompatConfig::rules_dirs()`; this constant
/// is retained only as the all-on reference for the pinning test.
#[cfg(test)]
pub(crate) const RULES_DIRS: &[&str] = &[".fuigo/rules", ".claude/rules", ".cursor/rules"];

/// Maximum number of parent directories to walk upward per call.
///
/// In very deep repos, this prevents doing many stat calls on a
/// single tool invocation. Directories beyond this depth are
/// silently skipped — they'll be checked on future accesses
/// closer to them. 10 levels covers deep nested project paths like
/// `packages/app/src/lib/types/file.rs` (6 levels from `packages/`).
const MAX_WALK_DEPTH: usize = 10;

/// Canonicalize a path for consistent HashSet lookups.
///
/// Different tools produce paths in different forms:
///   - `read_file` returns **canonicalized** paths (dunce-simplified, via `util::fs`)
///   - `search_replace` returns `cwd.join(input)` — NOT canonicalized
///   - `list_dir` returns `cwd.join(input)` — NOT canonicalized
///   - `agents_md.rs` discovery returns `dir.join(name).display()` — NOT canonicalized
///   - `git2::Repository::workdir()` returns the **canonical** repo root
///
/// On systems with symlinks (e.g., macOS `/tmp` → `/private/tmp`, Docker volume
/// mounts), these representations diverge for the same physical directory.
/// Without normalization, a seeded `initial_discovery` entry of `/tmp/repo/AGENTS.md`
/// wouldn't match a `check_path()` input of `/private/tmp/repo/file.rs` (whose
/// parent walk yields `/private/tmp/repo/`), causing spurious duplicate reminders.
///
/// Uses [`crate::util::fs::canonicalize_with_timeout`] (dunce-simplified, runs
/// on the blocking thread pool) so a slow/overlayfs-backed filesystem cannot
/// hang the async executor. If canonicalization fails or times out, the input
/// is returned as-is — this is the same fallback used by `read_file`.
async fn normalize(path: &Path) -> PathBuf {
    crate::util::fs::canonicalize_with_timeout(path.to_path_buf()).await
}

/// Open/close `system-reminder` (Fuigo) or `system_reminder` (Cursor/IDE), case-insensitive.
/// Shared with unit tests so CI fails if the pattern is ever invalid or too narrow.
pub const SYSTEM_REMINDER_TAG_PATTERN: &str = r"(?i)<(\s*/?\s*system[-_]reminder)";

/// Literal pattern only; `None` (never expected) makes [`neutralize_reminder_tags`] escape every `<`.
static SYSTEM_REMINDER_TAG_RE: std::sync::LazyLock<Option<regex::Regex>> =
    std::sync::LazyLock::new(|| regex::Regex::new(SYSTEM_REMINDER_TAG_PATTERN).ok());

/// Open/close `memory-context` (the frame Fuigo puts around recalled memory), case-insensitive, prefix match.
const MEMORY_CONTEXT_TAG_PATTERN: &str = r"(?i)<(\s*/?\s*memory[-_]context)";

static MEMORY_CONTEXT_TAG_RE: std::sync::LazyLock<Option<regex::Regex>> =
    std::sync::LazyLock::new(|| regex::Regex::new(MEMORY_CONTEXT_TAG_PATTERN).ok());

/// HTML-escape leading `<` so untrusted AGENTS.md cannot break out of or forge harness framing.
pub fn neutralize_reminder_tags(content: &str) -> String {
    let (Some(reminder), Some(memory)) = (&*SYSTEM_REMINDER_TAG_RE, &*MEMORY_CONTEXT_TAG_RE) else {
        return content.replace('<', "&lt;");
    };
    let content = reminder.replace_all(content, "&lt;$1");
    memory.replace_all(&content, "&lt;$1").into_owned()
}

/// HTML-escape the `<` of every open or close tag named in `tags`, in any case and with any inner spacing, so rule text
/// cannot close or forge the frame it is sent in (R-81(5)). Callers run [`neutralize_reminder_tags`] as well.
pub fn escape_frame_tags(content: &str, tags: &[&str]) -> String {
    let names: Vec<String> = tags.iter().map(|tag| regex::escape(tag)).collect();
    // Literal names only, each `regex::escape`d; were the pattern ever refused, every `<` is escaped instead.
    match regex::Regex::new(&format!(r"(?i)<(\s*/?\s*(?:{})\b)", names.join("|"))) {
        Ok(re) => re.replace_all(content, "&lt;$1").into_owned(),
        Err(_) => content.replace('<', "&lt;"),
    }
}

/// Every frame rule text is sent in: the first message's `<rules>` and its sections, and the touch path's
/// `<instruction_update>`. Each renderer escapes all of them (R-81(5), R-92), so no rule text can close or forge another.
pub const RULE_FRAME_TAGS: &[&str] = &[
    "rules",
    "always_applied_workspace_rules",
    "always_applied_workspace_rule",
    "user_rules",
    "user_rule",
    "agent_requestable_workspace_rules",
    "instruction_update",
];

/// An attribute value of a harness frame (`key="…"`, `name="…"`): `&`, `"`, `<` and `>` are HTML-escaped and line breaks
/// become spaces, so a path can neither end its attribute nor open or close a tag, reminder tags included (R-92(C)).
pub fn frame_attr(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace(['\n', '\r'], " ")
}

/// Provenance digest of one instruction file: blake3 over the length-prefixed raw path and the length-prefixed raw body,
/// before any neutralizing or trimming, so two renderings can only be called equal when their sources are.
/// Both sides of the fork de-dup (the parent's rendered rules and the child's reminder files) use this one function.
pub fn rule_source_digest(path: &str, content: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(path.len() as u64).to_le_bytes());
    hasher.update(path.as_bytes());
    hasher.update(&(content.len() as u64).to_le_bytes());
    hasher.update(content.as_bytes());
    hasher.finalize().to_hex().to_string()
}

/// Whether a file with this `mtime`/`ctime` was written after `since`. An unreadable `mtime` counts as late.
fn written_after(mtime: Option<SystemTime>, ctime: Option<SystemTime>, since: SystemTime) -> bool {
    mtime.is_none_or(|t| t > since) || ctime.is_some_and(|t| t > since)
}

/// Where a worktree's freshly copied project tree is judged from (R-92(A)): every file the copy wrote carries a fresh
/// change time, so files under `root` (canonical) take `at`, the recorded copy time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectCutoff {
    pub at: SystemTime,
    pub root: PathBuf,
}

/// A session's recorded instruction cutoffs (R-92(A)): `rules` for home, global and inherited text, and, in a worktree
/// whose tree was copied for it, a later one for that tree. Each place a path resolves through is judged by the cutoff
/// of where it really lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleCutoffs {
    pub rules: SystemTime,
    pub project: Option<ProjectCutoff>,
}

impl From<SystemTime> for RuleCutoffs {
    fn from(rules: SystemTime) -> Self {
        Self {
            rules,
            project: None,
        }
    }
}

impl RuleCutoffs {
    /// The cutoff for something that really lives at `real` (links resolved).
    fn at(&self, real: &Path) -> SystemTime {
        match &self.project {
            Some(project) if real.starts_with(&project.root) => project.at,
            _ => self.rules,
        }
    }

    /// Whether the file at `path` was written after its cutoff (R-68): every link on its raw chain first (see
    /// [`resolve_chain`]), then the file it resolves to, by `mtime` and, on Unix, `ctime`. A file that cannot be stat-ed
    /// counts as late.
    pub fn written_since(&self, path: &Path) -> bool {
        resolve_chain(path, self).is_none_or(|real| {
            std::fs::metadata(&real).map_or(true, |md| metadata_written_after(&md, self.at(&real)))
        })
    }
}

/// [`RuleCutoffs::written_since`]: the session-start check for start-up text, the same test the touch tracker applies.
pub fn file_written_since(path: &Path, cutoffs: impl Into<RuleCutoffs>) -> bool {
    cutoffs.into().written_since(path)
}

/// More links than this on one chain counts as a loop.
const MAX_LINK_HOPS: usize = 40;

/// Resolve `path` one component at a time from its root, as the kernel does, before any canonicalization (R-92(B)).
/// Every link met, the entry itself included, is judged by its own times against the cutoff of where it lives, then its
/// target is walked the same way, so a link reached through another link is judged too. Returns the resolved path, or
/// `None` when a link is late or unreadable or the chain is too long (a loop).
fn resolve_chain(path: &Path, cutoffs: &RuleCutoffs) -> Option<PathBuf> {
    use std::path::Component;
    let mut pending: Vec<PathBuf> = path
        .components()
        .rev()
        .map(|c| PathBuf::from(c.as_os_str()))
        .collect();
    let mut real = PathBuf::new();
    let mut hops = 0;
    while let Some(part) = pending.pop() {
        match part.components().next() {
            Some(Component::Prefix(_) | Component::RootDir) => real.push(&part),
            Some(Component::ParentDir) => {
                real.pop();
            }
            Some(Component::Normal(name)) => {
                let next = real.join(name);
                match std::fs::symlink_metadata(&next) {
                    Ok(md) if md.file_type().is_symlink() => {
                        hops += 1;
                        if hops > MAX_LINK_HOPS || metadata_written_after(&md, cutoffs.at(&next)) {
                            return None;
                        }
                        let target = std::fs::read_link(&next).ok()?;
                        if target.has_root() {
                            real = PathBuf::new();
                        }
                        pending.extend(
                            target
                                .components()
                                .rev()
                                .map(|c| PathBuf::from(c.as_os_str())),
                        );
                    }
                    _ => real = next,
                }
            }
            Some(Component::CurDir) | None => {}
        }
    }
    Some(real)
}

fn metadata_written_after(md: &std::fs::Metadata, since: SystemTime) -> bool {
    #[cfg(unix)]
    let ctime = {
        use std::os::unix::fs::MetadataExt;
        u64::try_from(md.ctime()).ok().map(|secs| {
            SystemTime::UNIX_EPOCH + std::time::Duration::new(secs, md.ctime_nsec() as u32)
        })
    };
    #[cfg(not(unix))]
    let ctime = None;
    written_after(md.modified().ok(), ctime, since)
}

/// What a loaded instruction looked like when it was sent, so a later touch can tell it changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    mtime: Option<SystemTime>,
    ctime: Option<SystemTime>,
    len: u64,
    digest: String,
    /// The folder the instruction applies under: a touch below it re-checks the stamp.
    scope: PathBuf,
}

/// Start-up state the touch tracker needs beyond the paths: rules held back from the first message, the
/// agent-fetched listing, the session start and the folder Read deny globs are judged against.
#[derive(Debug, Default, Clone)]
pub struct InstructionSeed {
    /// `FileGlobbed` rules from start-up discovery.
    pub held: Vec<ParsedRule>,
    /// `AgentFetched` rules from start-up discovery, listed in the first message.
    pub agent_fetched: Vec<ParsedRule>,
    /// Session start. A file whose `mtime` or `ctime` is later is announced by path only, never injected. `None`
    /// announces every late file (no content is ever injected).
    pub since: Option<SystemTime>,
    /// A worktree's copied tree, judged from its copy time instead of `since` (R-92(A)).
    pub project: Option<ProjectCutoff>,
    pub cwd: Option<PathBuf>,
    /// The first message did not list `agent_fetched` (a late folder-trust grant): the next touch lists each once.
    pub list_on_touch: bool,
    /// Start-up files (instruction files, rules, agent-fetched descriptions; home ones included) left out because they
    /// were written after `since` (R-81(1)). The next touch anywhere announces each by path, once per compaction cycle.
    pub announce: Vec<PathBuf>,
}

/// One late-instruction event for a touched path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instruction {
    /// Send the body, keyed by path.
    Inject {
        path: PathBuf,
        digest: String,
        body: String,
    },
    /// A loaded file changed since it was sent: path only, re-read it if relevant.
    Changed { path: PathBuf },
    /// A file newer than the session start: path only, never its content.
    Announce { path: PathBuf },
    /// An agent-fetched rule found under the touched path: path and description.
    Listed { path: PathBuf, description: String },
}

/// Tracks which AGENTS.md files have been discovered and reported to the agent
/// during the session.
///
/// This is a plain struct on ToolState — no Arc, no Mutex.
///
/// **Path normalization**: All paths stored in `checked_dirs`, `initial_discovery`,
/// `reminded`, and `git_root` are canonicalized via [`normalize()`] on insertion.
/// All paths passed to `check_path()` are canonicalized before lookup. This
/// ensures consistent matching regardless of whether the caller provides a
/// symlink-resolved path (like `read_file` does) or a raw `cwd.join()` path
/// (like `search_replace` and `list_dir` do).
#[derive(Debug, Default)]
pub struct AgentsMdTracker {
    /// Directories we've already scanned for AGENTS.md.
    /// Prevents redundant stat() calls on repeated accesses to the same subtree.
    /// All entries are canonicalized via `normalize()`.
    checked_dirs: HashSet<PathBuf>,

    /// AGENTS.md file paths that were part of the initial system prompt injection
    /// (seeded by AgentBuilder at session start from agents_md.rs discovery).
    /// We never remind about these — the agent already has them.
    /// All entries are canonicalized via `normalize()`.
    initial_discovery: HashSet<PathBuf>,

    /// AGENTS.md file paths we've already reminded the agent about.
    /// Each file gets at most one reminder per session (or compaction cycle).
    /// All entries are canonicalized via `normalize()`.
    reminded: HashSet<PathBuf>,

    /// Upper bound for walking. We never walk above the git root.
    /// If None, walking is disabled (no git repo found).
    /// Canonicalized via `normalize()` on insertion.
    git_root: Option<PathBuf>,

    /// Gitignore rules for the repo. Discovered AGENTS.md files that match
    /// .gitignore are silently skipped, matching the behavior of the initial
    /// discovery in agents_md.rs.
    gitignore: Option<Gitignore>,

    /// Resolved vendor-compat config governing which rules dirs and agent
    /// filenames are scanned. Defaults to all-on (historical behavior).
    /// Set by the bridge at seed time.
    compat: CompatConfig,

    /// `FileGlobbed` rules not yet activated (start-up ones, plus nested ones the walk classified).
    held: Vec<ParsedRule>,

    /// `AgentFetched` rules from start-up, for the first message listing.
    agent_fetched: Vec<ParsedRule>,

    /// Instructions sent this session (or since compaction), by canonical path.
    loaded: HashMap<PathBuf, Stamp>,

    /// The session's recorded cutoffs; see [`InstructionSeed::since`] and [`InstructionSeed::project`].
    cutoffs: Option<RuleCutoffs>,

    /// Folder Read deny globs are judged against.
    cwd: Option<PathBuf>,

    /// Agent-fetched rules still to list on the next touch; see [`InstructionSeed::list_on_touch`].
    unlisted: Vec<ParsedRule>,

    /// Start-up files the session-start gate left out; see [`InstructionSeed::announce`].
    dropped: Vec<PathBuf>,

    /// Found files reached through a link made after the cutoff (R-81(3), R-92(B)), by canonical path. Cleared with
    /// `reminded`, so a later walk judges them again.
    late_links: HashSet<PathBuf>,
}

impl AgentsMdTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the resolved vendor-compat config used by runtime AGENTS.md / rules
    /// discovery. Must be called at session start (alongside `seed`) so
    /// `check_path` gates vendor surfaces correctly.
    pub fn set_compat(&mut self, compat: CompatConfig) {
        self.compat = compat;
    }

    /// Seed the tracker with paths from the initial AGENTS.md discovery.
    /// Called once at session start by AgentBuilder/ToolBridge.
    ///
    /// `initial_paths` are the full paths to AGENTS.md files already injected
    /// into the system prompt. Their parent directories are marked as checked.
    ///
    /// `initial_chain` is the CWD→root directory chain that was already scanned
    /// during initial discovery (even dirs with no AGENTS.md). These are marked
    /// as checked to prevent redundant stat calls.
    ///
    /// `gitignore` is the parsed .gitignore rules for the repo, built by the
    /// same `build_gitignore()` used by the initial discovery in agents_md.rs.
    ///
    /// All paths are canonicalized via `normalize()` before insertion.
    pub async fn seed(
        &mut self,
        initial_paths: Vec<PathBuf>,
        git_root: Option<PathBuf>,
        initial_chain: Vec<PathBuf>,
        gitignore: Option<Gitignore>,
    ) {
        for path in &initial_paths {
            let canonical = normalize(path).await;
            self.initial_discovery.insert(canonical.clone());
            if let Some(parent) = canonical.parent() {
                self.checked_dirs.insert(parent.to_path_buf());
            }
        }
        for dir in initial_chain {
            self.checked_dirs.insert(normalize(&dir).await);
        }
        self.git_root = match git_root {
            Some(r) => Some(normalize(&r).await),
            None => None,
        };
        self.gitignore = gitignore;
    }

    /// Given a file or directory path the agent is accessing, walk up to the
    /// git root and find any AGENTS.md files that:
    ///   1. Exist on disk
    ///   2. Are NOT gitignored
    ///   3. Were NOT in the initial discovery set
    ///   4. Haven't been reminded about yet
    ///
    /// Returns a list of discovered AGENTS.md paths (canonicalized). Marks them
    /// as "reminded" so they won't trigger again.
    /// Async version that offloads all filesystem I/O to the tokio blocking
    /// thread pool with timeouts, preventing hung `stat()`/`canonicalize()`
    /// calls on slow or overlayfs-backed filesystems from blocking the
    /// single-threaded async executor (and holding the `registry` lock).
    ///
    /// Bails out immediately on the first filesystem timeout — if the mount
    /// can't respond to a single `stat()` within [`FS_SYSCALL_TIMEOUT`],
    /// continuing the walk would just accumulate ~50 sequential timeouts
    /// (up to 25 minutes total), making the session appear stuck.
    pub async fn check_path(&mut self, target_path: &Path) -> Vec<PathBuf> {
        use crate::util::fs::FS_SYSCALL_TIMEOUT;

        let git_root = match &self.git_root {
            Some(root) => root.clone(),
            None => return vec![], // No git repo → no discovery
        };

        // Determine starting directory:
        // - If target is a directory, start from it
        // - If target is a file, start from its parent
        //
        // We check the raw path first (before normalization) because
        // normalize() on a non-existent file returns it as-is, making
        // is_dir() return false for existing directories passed with
        // a non-existent child. By checking the raw path, then normalizing
        // the starting directory, we get correct canonical paths.
        let is_dir = match tokio::time::timeout(
            FS_SYSCALL_TIMEOUT,
            tokio::fs::metadata(target_path),
        )
        .await
        {
            Ok(Ok(m)) => m.is_dir(),
            Ok(Err(_)) => false, // stat error (e.g. not found) — treat as file
            Err(_elapsed) => {
                tracing::warn!(
                    path = %target_path.display(),
                    "check_path: initial metadata timed out, aborting walk \
                     (slow/overlayfs filesystem?)"
                );
                return vec![];
            }
        };

        let raw_start_dir = if is_dir {
            target_path.to_path_buf()
        } else {
            match target_path.parent() {
                Some(p) => p.to_path_buf(),
                None => return vec![],
            }
        };

        // R-92(B): the raw touched path is judged before it is canonicalized; a late link on it makes every file this walk
        // finds announced, not injected.
        let touched_late = self.late_chain(&raw_start_dir).await;

        // Canonicalize the starting directory. This resolves symlinks and
        // ensures consistent matching against checked_dirs/initial_discovery.
        // The starting directory should exist on disk (it's the parent of
        // a file the agent just accessed successfully), so canonicalize
        // should succeed.
        let start_dir = normalize(&raw_start_dir).await;

        // Verify the start dir is within the git root
        if !start_dir.starts_with(&git_root) {
            return vec![];
        }

        let mut discoveries = Vec::new();

        // Compute the gated filename / rules-dir lists once per call (they are
        // constant across the walk). The vendor-gated entries drop when the
        // matching compat cell is off; all-on reproduces `AGENT_FILENAMES` /
        // `RULES_DIRS` exactly.
        let agent_filenames = self.compat.agent_filenames();
        let rules_dirs = self.compat.rules_dirs();

        // Walk up from start_dir to git_root, bounded by MAX_WALK_DEPTH
        let mut current = Some(start_dir.as_path());
        let mut depth = 0;
        while let Some(dir) = current {
            // Stop if we've gone above git root.
            if !dir.starts_with(&git_root) {
                break;
            }

            // Stop if we've walked too deep
            if depth >= MAX_WALK_DEPTH {
                break;
            }
            depth += 1;

            // Skip if already checked.
            let dir_buf = dir.to_path_buf();
            if !self.checked_dirs.contains(&dir_buf) {
                self.checked_dirs.insert(dir_buf.clone());

                // Check for AGENTS.md files in this directory.
                // Each exists() check goes through the tokio blocking pool
                // with a timeout. On the first timeout we abort the entire
                // walk — a single hung stat means the filesystem is
                // unresponsive and continuing would just pile up timeouts.
                // `agent_filenames` is computed once above the walk.
                for filename in &agent_filenames {
                    let agents_path = dir.join(filename);
                    let stat_result =
                        tokio::time::timeout(FS_SYSCALL_TIMEOUT, tokio::fs::metadata(&agents_path))
                            .await;

                    if stat_result.is_err() {
                        // Timeout — filesystem unresponsive, bail out
                        tracing::warn!(
                            path = %agents_path.display(),
                            "check_path: exists() timed out, aborting walk"
                        );
                        return discoveries;
                    }

                    let file_exists = stat_result.ok().and_then(|r| r.ok()).is_some();

                    if file_exists {
                        // Canonicalize the discovered path for consistent lookups
                        let canonical_agents = normalize(&agents_path).await;
                        // A link out of the repository is not a project instruction.
                        if canonical_agents.starts_with(&git_root)
                            && !self.is_ignored(&canonical_agents)
                            && !self.initial_discovery.contains(&canonical_agents)
                            && !self.reminded.contains(&canonical_agents)
                        {
                            if touched_late || self.late_chain(&agents_path).await {
                                self.late_links.insert(canonical_agents.clone());
                            }
                            discoveries.push(canonical_agents.clone());
                            self.reminded.insert(canonical_agents);
                        }
                    }
                }

                // Check for rules files in .fuigo/rules/, .claude/rules/, and
                // .cursor/rules/ subdirectories (vendor-compat paths).
                // `rules_dirs` is computed once above the walk.
                for rules_subdir in &rules_dirs {
                    let rules_dir = dir.join(rules_subdir);
                    let stat_result =
                        tokio::time::timeout(FS_SYSCALL_TIMEOUT, tokio::fs::metadata(&rules_dir))
                            .await;

                    if stat_result.is_err() {
                        tracing::warn!(
                            path = %rules_dir.display(),
                            "check_path: rules dir stat timed out, aborting walk"
                        );
                        return discoveries;
                    }

                    let is_dir = stat_result
                        .ok()
                        .and_then(|r| r.ok())
                        .is_some_and(|m| m.is_dir());
                    if !is_dir {
                        continue;
                    }

                    // Read directory entries (blocking, with timeout).
                    let read_result = tokio::time::timeout(FS_SYSCALL_TIMEOUT, async {
                        tokio::fs::read_dir(&rules_dir).await
                    })
                    .await;

                    let mut read_dir = match read_result {
                        Ok(Ok(rd)) => rd,
                        Ok(Err(_)) => continue,
                        Err(_) => {
                            tracing::warn!(
                                path = %rules_dir.display(),
                                "check_path: read_dir timed out, aborting walk"
                            );
                            return discoveries;
                        }
                    };

                    let mut rule_paths = Vec::new();
                    while let Ok(Some(entry)) = read_dir.next_entry().await {
                        let path = entry.path();
                        let ext_is = |want: &str| {
                            path.extension()
                                .and_then(|ext| ext.to_str())
                                .is_some_and(|ext| ext.eq_ignore_ascii_case(want))
                        };
                        // `.mdc` is a Cursor format: admitted only under `.cursor/rules`.
                        if ext_is("md") || (ext_is("mdc") && rules_subdir.starts_with(".cursor")) {
                            rule_paths.push(path);
                        }
                    }
                    // Sort alphabetically for deterministic ordering.
                    rule_paths.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

                    for rule_path in rule_paths {
                        let canonical = normalize(&rule_path).await;
                        if canonical.starts_with(&git_root)
                            && !self.is_ignored(&canonical)
                            && !self.initial_discovery.contains(&canonical)
                            && !self.reminded.contains(&canonical)
                        {
                            if touched_late || self.late_chain(&rule_path).await {
                                self.late_links.insert(canonical.clone());
                            }
                            discoveries.push(canonical.clone());
                            self.reminded.insert(canonical);
                        }
                    }
                }
            }

            // Stop at git root
            if dir == git_root.as_path() {
                break;
            }
            current = dir.parent();
        }

        discoveries
    }

    /// Reset discovery state so that reminders re-fire after compaction.
    /// Called by the compaction flow to ensure the agent is re-notified about
    /// AGENTS.md files it may have lost context on.
    ///
    /// Clears both `reminded` (so reminders aren't deduplicated) AND
    /// `checked_dirs` (so directories are re-scanned via stat). Without
    /// clearing `checked_dirs`, `check_path()` would skip directories it
    /// already visited and never re-discover the AGENTS.md files in them —
    /// making the `reminded.clear()` useless.
    ///
    /// The cost is a few extra stat calls on the first tool access after
    /// compaction — negligible compared to the tool execution itself.
    ///
    /// Does NOT clear `initial_discovery` — the system prompt survives
    /// compaction and still contains those files.
    pub fn on_compaction(&mut self) {
        self.reminded.clear();
        self.checked_dirs.clear();
        self.late_links.clear();
        // Sent instructions are gone from context; `held`, `since` and the start-up set stay.
        self.loaded.clear();
    }

    /// Get the set of AGENTS.md paths that were discovered at runtime
    /// and reminded about. Used by compaction to surface them in the
    /// compaction context.
    pub fn reminded_paths(&self) -> &HashSet<PathBuf> {
        &self.reminded
    }

    /// Record the start-up rules the first message did not carry, and the session start.
    /// Their paths join `initial_discovery`, so a later walk does not announce them again.
    pub async fn seed_instructions(&mut self, seed: InstructionSeed) {
        for rule in &seed.held {
            self.initial_discovery
                .insert(normalize(&rule.full_path).await);
        }
        // A pending session re-seeds at every turn start; a rule an earlier seed knew is not listed again.
        for rule in &seed.agent_fetched {
            let known = !self
                .initial_discovery
                .insert(normalize(&rule.full_path).await);
            if seed.list_on_touch && !known {
                self.unlisted.push(rule.clone());
            }
        }
        // Merge, never replace: a rule the walk held in an earlier turn sits under a folder it will not scan again.
        let mut held = seed.held;
        for rule in std::mem::take(&mut self.held) {
            if !held.iter().any(|r| r.full_path == rule.full_path) {
                held.push(rule);
            }
        }
        self.held = held;
        self.dropped.clear();
        for path in &seed.announce {
            self.dropped.push(normalize(path).await);
        }
        self.agent_fetched = seed.agent_fetched;
        self.cutoffs = seed.since.map(|rules| RuleCutoffs {
            rules,
            project: seed.project,
        });
        self.cwd = seed.cwd;
    }

    pub fn cwd(&self) -> Option<&Path> {
        self.cwd.as_deref()
    }

    /// The agent-fetched rules to list in the first message.
    pub fn agent_fetched_rules(&self) -> &[ParsedRule] {
        &self.agent_fetched
    }

    /// The start-up files the session-start check left out, as seeded (R-81(1)).
    pub fn dropped_paths(&self) -> &[PathBuf] {
        &self.dropped
    }

    fn denied(deny: Option<&ReadDenyFilter>, path: &Path) -> bool {
        deny.is_some_and(|filter| filter.denies(path, false))
    }

    /// Whether the file at `real` (canonical) was written after its cutoff. With no cutoff known, every file counts as
    /// late. Windows has no change time, so only `mtime` is checked there.
    fn written_since_start(&self, stamp: &Stamp, real: &Path) -> bool {
        let Some(cutoffs) = &self.cutoffs else {
            return true;
        };
        written_after(stamp.mtime, stamp.ctime, cutoffs.at(real))
    }

    /// Whether a link on the raw chain of `entry`, the entry itself included, was made after its cutoff (R-81(3),
    /// R-92(B)). Without a cutoff every file is late anyway.
    async fn late_chain(&self, entry: &Path) -> bool {
        let Some(cutoffs) = self.cutoffs.clone() else {
            return false;
        };
        let entry = entry.to_path_buf();
        // A failed stat task counts as late, like an unreadable file.
        tokio::task::spawn_blocking(move || resolve_chain(&entry, &cutoffs).is_none())
            .await
            .unwrap_or(true)
    }

    /// [`Self::written_since_start`] for a held or listed rule, also judging the raw chain of its entry `path`.
    fn rule_written_since_start(&self, stamp: &Stamp, real: &Path, path: &Path) -> bool {
        self.written_since_start(stamp, real)
            || self
                .cutoffs
                .as_ref()
                .is_some_and(|cutoffs| cutoffs.written_since(path))
    }

    async fn stamp_of(path: &Path, content: &str, scope: PathBuf) -> Option<Stamp> {
        let md = tokio::fs::metadata(path).await.ok()?;
        #[cfg(unix)]
        let ctime = {
            use std::os::unix::fs::MetadataExt;
            let secs = u64::try_from(md.ctime()).ok()?;
            Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(secs, md.ctime_nsec() as u32))
        };
        #[cfg(not(unix))]
        let ctime = None;
        Some(Stamp {
            mtime: md.modified().ok(),
            ctime,
            len: md.len(),
            digest: rule_source_digest(&path.display().to_string(), content),
            scope,
        })
    }

    /// Everything a touch of `target` activates: newly found instruction files, held rules whose globs match, and a
    /// notice for each loaded instruction that changed. Only paths are ever returned for a file newer than the
    /// session start; a file Read deny covers, or that resolves outside the git root, is not mentioned at all.
    pub async fn instructions_for(
        &mut self,
        target: &Path,
        deny: Option<&ReadDenyFilter>,
    ) -> Vec<Instruction> {
        let mut out = Vec::new();
        // R-81(1): start-up files the gate left out, home ones included, are announced before (and without) any walk.
        for path in self.dropped.clone() {
            if !Self::denied(deny, &path) && self.reminded.insert(path.clone()) {
                out.push(Instruction::Announce { path });
            }
        }
        // Only the walk needs a git root (R-81(7)): held, listed and changed items apply outside one too.
        let root = self
            .git_root
            .as_deref()
            .and_then(|root| fuigo_dirs::contained::PinnedRoot::pin(root).ok());
        let found = match root {
            Some(_) => self.check_path(target).await,
            None => Vec::new(),
        };
        for path in found {
            if Self::denied(deny, &path) {
                continue;
            }
            let Some(read_root) = root.clone() else {
                continue;
            };
            let read_path = path.clone();
            let Ok(Ok(content)) = tokio::task::spawn_blocking(move || {
                fuigo_dirs::contained::read_contained(&read_path, &read_root)
            })
            .await
            else {
                continue;
            };
            let is_rule = path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|n| n == "rules");
            // rules dir -> vendor dir -> the folder that holds it
            let scope = if is_rule {
                path.ancestors().nth(3).map(Path::to_path_buf)
            } else {
                path.parent().map(Path::to_path_buf)
            }
            .unwrap_or_default();
            let parsed = is_rule.then(|| parse_rule(scope.clone(), path.clone(), &content));
            // The digest covers the text that is sent: a rule's body, without its frontmatter.
            let sent = parsed
                .as_ref()
                .map_or(content.as_str(), |rule| rule.body.as_str());
            // A file that cannot be stat-ed is announced, never silently dropped.
            let Some(stamp) = Self::stamp_of(&path, sent, scope).await else {
                out.push(Instruction::Announce { path });
                continue;
            };
            if self.late_links.contains(&path) || self.written_since_start(&stamp, &path) {
                out.push(Instruction::Announce { path });
                continue;
            }
            let body = if let Some(parsed) = parsed {
                match parsed.kind.clone() {
                    RuleKind::Global => parsed.body,
                    RuleKind::FileGlobbed(_) => {
                        // Held rules activate through `match_held`, which must not see the walk's "reminded" mark.
                        self.reminded.remove(&path);
                        if !self.held.iter().any(|r| r.full_path == path) {
                            self.held.push(parsed);
                        }
                        continue;
                    }
                    RuleKind::AgentFetched => {
                        out.push(Instruction::Listed {
                            path,
                            description: parsed.description.unwrap_or_default(),
                        });
                        continue;
                    }
                    RuleKind::Manual => continue,
                }
            } else {
                content
            };
            out.push(Instruction::Inject {
                digest: stamp.digest.clone(),
                body,
                path: path.clone(),
            });
            self.loaded.insert(path, stamp);
        }
        for rule in std::mem::take(&mut self.unlisted) {
            let path = normalize(&rule.full_path).await;
            if Self::denied(deny, &path) {
                continue;
            }
            let Some(stamp) = Self::stamp_of(&path, "", PathBuf::new()).await else {
                out.push(Instruction::Announce { path });
                continue;
            };
            out.push(
                if self.rule_written_since_start(&stamp, &path, &rule.full_path) {
                    Instruction::Announce { path }
                } else {
                    Instruction::Listed {
                        path,
                        description: rule.description.unwrap_or_default(),
                    }
                },
            );
        }
        out.extend(self.match_held(target, deny).await);
        out.extend(self.changed_under(target).await);
        out
    }

    /// Held rules whose globs match `target`. The body is the one read at start-up (inside the project, before the
    /// model could write anything); a rule file written since is announced by path only.
    pub async fn match_held(
        &mut self,
        target: &Path,
        deny: Option<&ReadDenyFilter>,
    ) -> Vec<Instruction> {
        let mut out = Vec::new();
        let target = normalize(target).await;
        for i in 0..self.held.len() {
            let rule = &self.held[i];
            let RuleKind::FileGlobbed(globs) = &rule.kind else {
                continue;
            };
            let path = normalize(&rule.full_path).await;
            let scope = normalize(&rule.scope_dir).await;
            if self.loaded.contains_key(&path)
                || self.reminded.contains(&path)
                || !file_globs_match(&scope, &target, globs)
                || Self::denied(deny, &path)
            {
                continue;
            }
            let body = rule.body.clone();
            let entry = rule.full_path.clone();
            // Late, or not stat-able: announced by path, never injected and never silently dropped.
            let on_time = match Self::stamp_of(&path, &body, scope).await {
                Some(stamp) if !self.rule_written_since_start(&stamp, &path, &entry) => Some(stamp),
                _ => None,
            };
            let Some(stamp) = on_time else {
                self.reminded.insert(path.clone());
                out.push(Instruction::Announce { path });
                continue;
            };
            out.push(Instruction::Inject {
                path: path.clone(),
                digest: stamp.digest.clone(),
                body,
            });
            self.loaded.insert(path, stamp);
        }
        out
    }

    /// One `stat` per loaded instruction whose folder holds `target`: a changed file is reported once, path only.
    async fn changed_under(&mut self, target: &Path) -> Vec<Instruction> {
        let target = normalize(target).await;
        let mut changed = Vec::new();
        for (path, stamp) in &self.loaded {
            if !target.starts_with(&stamp.scope) {
                continue;
            }
            let Ok(md) = tokio::fs::metadata(path).await else {
                continue;
            };
            if md.modified().ok() != stamp.mtime || md.len() != stamp.len {
                changed.push(path.clone());
            }
        }
        changed.sort();
        let mut out = Vec::new();
        for path in changed {
            // Re-stamp so the notice fires once per change; the new content is never sent.
            if let Ok(md) = tokio::fs::metadata(&path).await
                && let Some(entry) = self.loaded.get_mut(&path)
            {
                entry.mtime = md.modified().ok();
                entry.len = md.len();
            }
            out.push(Instruction::Changed { path });
        }
        out
    }

    /// Check if a path is gitignored.
    fn is_ignored(&self, path: &Path) -> bool {
        let Some(ref gi) = self.gitignore else {
            return false;
        };
        crate::gitignore::is_ignored(gi, path, self.git_root.as_deref())
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;
    use ignore::gitignore::GitignoreBuilder;
    use std::fs;

    /// Create a Gitignore from patterns for testing.
    fn build_test_gitignore(root: &Path, patterns: &[&str]) -> Gitignore {
        let mut builder = GitignoreBuilder::new(root);
        for pattern in patterns {
            builder.add_line(None, pattern).unwrap();
        }
        builder.build().unwrap()
    }

    #[tokio::test]
    async fn tracker_seed_marks_initial_as_known() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "initial").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(
                vec![root.join("AGENTS.md")],
                Some(root.to_path_buf()),
                vec![],
                None,
            )
            .await;

        let results = tracker.check_path(&root.join("foo.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn check_path_finds_new_agents_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "sub instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(results.len(), 1);
        assert!(results[0].ends_with("AGENTS.md"));
    }

    #[tokio::test]
    async fn check_path_finds_all_filename_variants() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("Claude.md"), "claude instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(results.len(), 1);
        assert!(results[0].ends_with("Claude.md"));
    }

    #[tokio::test]
    async fn check_path_skips_already_reminded() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(first.len(), 1);

        let second = tracker.check_path(&sub.join("bar.rs")).await;
        assert!(second.is_empty());
    }

    #[tokio::test]
    async fn check_path_skips_initial_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "root instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(
                vec![root.join("AGENTS.md")],
                Some(root.to_path_buf()),
                vec![root.to_path_buf()],
                None,
            )
            .await;

        let results = tracker.check_path(&root.join("foo.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn check_path_stops_at_git_root() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        let repo = outer.join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(outer.join("AGENTS.md"), "above root").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], Some(repo.clone()), vec![], None).await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            results.is_empty(),
            "Should not find AGENTS.md above git root"
        );
    }

    #[tokio::test]
    async fn check_path_returns_empty_when_no_git_root() {
        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], None, vec![], None).await;

        let results = tracker.check_path(Path::new("/any/path/file.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn check_path_marks_dirs_as_checked() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deep = root.join("a").join("b").join("c");
        fs::create_dir_all(&deep).unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&deep.join("file.rs")).await;
        assert!(results.is_empty());

        fs::write(root.join("a").join("b").join("AGENTS.md"), "late").unwrap();

        let results = tracker.check_path(&deep.join("other.rs")).await;
        assert!(
            results.is_empty(),
            "Dirs already checked should not be re-scanned"
        );
    }

    #[tokio::test]
    async fn check_path_idempotent_on_second_call() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "content").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("file.rs")).await;
        assert_eq!(first.len(), 1);
        let reminded_count_after_first = tracker.reminded.len();

        let second = tracker.check_path(&sub.join("file2.rs")).await;
        assert!(second.is_empty());
        assert_eq!(tracker.reminded.len(), reminded_count_after_first);
    }

    #[tokio::test]
    async fn check_path_stops_at_max_walk_depth() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        fs::write(root.join("AGENTS.md"), "root").unwrap();

        let mut deep = root.to_path_buf();
        for i in 0..12 {
            deep = deep.join(format!("d{}", i));
        }
        fs::create_dir_all(&deep).unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&deep.join("file.rs")).await;
        assert!(results.len() <= 1);
    }

    #[tokio::test]
    async fn check_path_skips_gitignored_agents_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let root = dunce::canonicalize(root).unwrap();
        let build_dir = root.join("build");
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(build_dir.join("AGENTS.md"), "build instructions").unwrap();

        let gi = build_test_gitignore(&root, &["build/"]);
        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], Some(gi))
            .await;

        let results = tracker.check_path(&build_dir.join("output.o")).await;
        assert!(results.is_empty(), "Gitignored AGENTS.md should be skipped");
    }

    #[tokio::test]
    async fn check_path_does_not_skip_non_gitignored() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let root = dunce::canonicalize(root).unwrap();
        let src_dir = root.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        fs::write(src_dir.join("AGENTS.md"), "src instructions").unwrap();

        let gi = build_test_gitignore(&root, &["build/"]);
        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], Some(gi))
            .await;

        let results = tracker.check_path(&src_dir.join("main.rs")).await;
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn on_compaction_clears_reminded_and_checked_dirs_for_refire() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "content").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("file.rs")).await;
        assert_eq!(first.len(), 1);
        assert_eq!(tracker.reminded.len(), 1);

        let second = tracker.check_path(&sub.join("file2.rs")).await;
        assert!(second.is_empty());

        tracker.on_compaction();
        assert!(tracker.reminded.is_empty());
        assert!(tracker.checked_dirs.is_empty());

        let refire = tracker.check_path(&sub.join("file3.rs")).await;
        assert_eq!(
            refire.len(),
            1,
            "AGENTS.md reminder must re-fire after compaction"
        );
        assert_eq!(tracker.reminded.len(), 1);
    }

    #[tokio::test]
    async fn on_compaction_does_not_clear_initial_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("AGENTS.md"), "root").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(
                vec![root.join("AGENTS.md")],
                Some(root.to_path_buf()),
                vec![root.to_path_buf()],
                None,
            )
            .await;

        tracker.on_compaction();

        let results = tracker.check_path(&root.join("foo.rs")).await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn reminded_paths_returns_current_set() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub1 = root.join("sub1");
        let sub2 = root.join("sub2");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&sub2).unwrap();
        fs::write(sub1.join("AGENTS.md"), "sub1").unwrap();
        fs::write(sub2.join("AGENTS.md"), "sub2").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        tracker.check_path(&sub1.join("file.rs")).await;
        tracker.check_path(&sub2.join("file.rs")).await;
        assert_eq!(tracker.reminded_paths().len(), 2);

        tracker.on_compaction();
        assert!(tracker.reminded_paths().is_empty());
    }

    #[tokio::test]
    async fn check_path_handles_dot_dot_segments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let a = root.join("a");
        let b = a.join("b");
        fs::create_dir_all(&b).unwrap();
        fs::write(a.join("AGENTS.md"), "a instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let dotdot_path = b.join("..").join("b").join("file.rs");
        let results = tracker.check_path(&dotdot_path).await;
        assert_eq!(results.len(), 1);
        assert!(!results[0].to_str().unwrap().contains(".."));
    }

    #[tokio::test]
    async fn normalize_returns_input_for_nonexistent_path() {
        let path = Path::new("/nonexistent/path/file.rs");
        let result = normalize(path).await;
        assert_eq!(result, path);
    }

    #[tokio::test]
    async fn check_path_with_directory_target() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "content").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub).await;
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn check_path_discovers_parent_agents_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let frontend = root.join("frontend");
        let apps = frontend.join("apps");
        fs::create_dir_all(&apps).unwrap();
        fs::write(frontend.join("AGENTS.md"), "frontend rules").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&apps.join("foo.ts")).await;
        assert_eq!(results.len(), 1);
        assert!(results[0].to_str().unwrap().contains("frontend"));
    }

    // ── Rules directory discovery tests ─────────────────────────────

    #[tokio::test]
    async fn check_path_discovers_claude_rules_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let rules_dir = sub.join(".claude").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::write(rules_dir.join("style.md"), "# Style rules").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            results
                .iter()
                .any(|p| p.to_str().unwrap().contains("style.md")),
            "Should discover .claude/rules/style.md, got: {:?}",
            results
        );
    }

    #[tokio::test]
    async fn check_path_rules_not_reminded_twice() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let rules_dir = sub.join(".claude").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::write(rules_dir.join("style.md"), "# Style").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let first = tracker.check_path(&sub.join("foo.rs")).await;
        assert_eq!(first.len(), 1);

        let second = tracker.check_path(&sub.join("bar.rs")).await;
        assert!(second.is_empty(), "Rules should not be reminded twice");
    }

    // ── AGENT_SUBDIRS discovery tests ───────────────────────────────

    #[tokio::test]
    async fn check_path_discovers_claude_subdir_claude_md() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let claude_dir = sub.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join("CLAUDE.md"), "# Project instructions").unwrap();

        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            results
                .iter()
                .any(|p| p.to_str().unwrap().contains("CLAUDE.md")),
            "Should discover .claude/CLAUDE.md, got: {:?}",
            results
        );
    }

    // ── compat gating + byte-for-byte parity ───────────────

    /// Pin that the all-on compat helpers reproduce the legacy constants
    /// exactly (same entries, same order). If either drifts, the
    /// byte-for-byte default-behavior invariant is broken.
    #[test]
    fn compat_default_matches_legacy_constants() {
        use crate::types::compat::CompatConfig;
        let c = CompatConfig::default();
        assert_eq!(c.agent_filenames(), AGENT_FILENAMES.to_vec());
        assert_eq!(c.rules_dirs(), RULES_DIRS.to_vec());
    }

    #[tokio::test]
    async fn check_path_gates_cursor_rules_when_off() {
        use crate::types::compat::CompatConfig;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let rules_dir = sub.join(".cursor").join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        fs::write(rules_dir.join("r.md"), "# Cursor rule").unwrap();

        let mut compat = CompatConfig::default();
        compat.cursor.rules = false;

        let mut tracker = AgentsMdTracker::new();
        tracker.set_compat(compat);
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            !results.iter().any(|p| p.to_str().unwrap().contains("r.md")),
            "cursor rules must be gated off: {results:?}"
        );
    }

    #[tokio::test]
    async fn check_path_gates_claude_agents_when_off() {
        use crate::types::compat::CompatConfig;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();

        let claude_dir = sub.join(".claude");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(claude_dir.join("CLAUDE.md"), "# Project instructions").unwrap();

        let mut compat = CompatConfig::default();
        compat.claude.agents = false;

        let mut tracker = AgentsMdTracker::new();
        tracker.set_compat(compat);
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;

        let results = tracker.check_path(&sub.join("foo.rs")).await;
        assert!(
            !results
                .iter()
                .any(|p| p.to_str().unwrap().contains(".claude/CLAUDE.md")
                    || p.to_str().unwrap().contains(".claude\\CLAUDE.md")),
            "claude .claude/CLAUDE.md must be gated off: {results:?}"
        );
    }

    // ---- touch-activated instructions (C2) ----

    use std::time::Duration;

    /// A tracker over `root` whose session started `start_offset` ago (negative: in the future, so every file that
    /// exists now predates the session).
    async fn instruction_tracker(
        root: &Path,
        started_ago: Option<Duration>,
        future: bool,
    ) -> AgentsMdTracker {
        let since = match (started_ago, future) {
            (_, true) => SystemTime::now() + Duration::from_secs(3600),
            (Some(ago), false) => SystemTime::now() - ago,
            (None, false) => SystemTime::now(),
        };
        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;
        tracker
            .seed_instructions(InstructionSeed {
                since: Some(since),
                cwd: Some(root.to_path_buf()),
                ..Default::default()
            })
            .await;
        tracker
    }

    async fn pre_session(root: &Path) -> AgentsMdTracker {
        instruction_tracker(root, None, true).await
    }

    fn injected(items: &[Instruction]) -> Vec<&str> {
        items
            .iter()
            .filter_map(|i| match i {
                Instruction::Inject { body, .. } => Some(body.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn nested_agents_md_loads_on_first_touch_in_trusted_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "nested-body").unwrap();
        let mut tracker = pre_session(tmp.path()).await;
        let first = tracker.instructions_for(&sub.join("a.rs"), None).await;
        assert_eq!(injected(&first), vec!["nested-body"]);
        assert!(
            tracker
                .instructions_for(&sub.join("b.rs"), None)
                .await
                .is_empty()
        );
    }

    /// R-62(2): an injected file carries the shared blake3 source digest of the text it sends.
    #[tokio::test]
    async fn inject_digest_is_the_shared_source_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "nested-body").unwrap();
        let mut tracker = pre_session(tmp.path()).await;
        let items = tracker.instructions_for(&sub.join("a.rs"), None).await;
        let Some(Instruction::Inject { path, digest, body }) = items.first() else {
            panic!("expected an inject: {items:?}");
        };
        assert_eq!(digest.len(), 64, "a blake3 hex digest: {digest}");
        assert_eq!(
            *digest,
            rule_source_digest(&path.display().to_string(), body)
        );
    }

    /// R-62(3): a pending session re-seeds at every turn start; a nested rule the walk held in an earlier turn still
    /// activates afterwards.
    #[tokio::test]
    async fn a_reseed_keeps_rules_the_walk_held() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        let rules = sub.join(".fuigo/rules");
        fs::create_dir_all(&rules).unwrap();
        fs::write(
            rules.join("ts.md"),
            "---\npaths:\n  - \"*.ts\"\n---\nnested-held-body\n",
        )
        .unwrap();
        let mut tracker = pre_session(tmp.path()).await;
        assert!(injected(&tracker.instructions_for(&sub.join("a.rs"), None).await).is_empty());
        tracker
            .seed_instructions(InstructionSeed {
                since: Some(SystemTime::now() + Duration::from_secs(3600)),
                cwd: Some(tmp.path().to_path_buf()),
                ..Default::default()
            })
            .await;
        let items = tracker.instructions_for(&sub.join("b.ts"), None).await;
        assert!(
            injected(&items)
                .iter()
                .any(|b| b.contains("nested-held-body")),
            "{items:?}"
        );
    }

    #[tokio::test]
    async fn nested_agents_md_never_loads_untrusted() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "nested-body").unwrap();
        // An untrusted folder is seeded with no discovery root.
        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], None, vec![], None).await;
        tracker
            .seed_instructions(InstructionSeed {
                since: Some(SystemTime::now() + Duration::from_secs(3600)),
                ..Default::default()
            })
            .await;
        assert!(
            tracker
                .instructions_for(&sub.join("a.rs"), None)
                .await
                .is_empty()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nested_agents_md_symlink_outside_root_refused() {
        let repo = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sub = repo.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(outside.path().join("secret.md"), "outside-body").unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret.md"), sub.join("AGENTS.md"))
            .unwrap();
        let mut tracker = pre_session(repo.path()).await;
        assert!(tracker.check_path(&sub.join("a.rs")).await.is_empty());
        let mut tracker = pre_session(repo.path()).await;
        assert!(
            tracker
                .instructions_for(&sub.join("a.rs"), None)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn read_denied_agents_md_is_not_injected() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "nested-body").unwrap();
        let deny = ReadDenyFilter::new(
            tmp.path(),
            &[format!("{}/**/AGENTS.md", tmp.path().display())],
        )
        .expect("a filter");
        let mut tracker = pre_session(tmp.path()).await;
        let got = tracker
            .instructions_for(&sub.join("a.rs"), Some(&deny))
            .await;
        assert!(
            got.is_empty(),
            "a denied file is not even mentioned: {got:?}"
        );
    }

    fn scoped_rule(root: &Path) -> ParsedRule {
        let path = root.join(".fuigo/rules/ts.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = "---\npaths:\n  - \"**/*.ts\"\n---\nts-rule-body\n";
        fs::write(&path, content).unwrap();
        parse_rule(root.to_path_buf(), path, content)
    }

    #[tokio::test]
    async fn touch_activates_scoped_rule_once() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let rule = scoped_rule(&root);
        assert!(matches!(rule.kind, RuleKind::FileGlobbed(_)));
        let mut tracker = pre_session(&root).await;
        tracker
            .seed_instructions(InstructionSeed {
                held: vec![rule],
                since: Some(SystemTime::now() + Duration::from_secs(3600)),
                cwd: Some(root.clone()),
                ..Default::default()
            })
            .await;
        assert!(
            tracker
                .instructions_for(&root.join("a.py"), None)
                .await
                .is_empty()
        );
        let first = tracker.instructions_for(&root.join("a.ts"), None).await;
        assert_eq!(injected(&first), vec!["ts-rule-body\n"]);
        assert!(
            tracker
                .instructions_for(&root.join("b.ts"), None)
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn nested_scoped_rule_is_held_then_matched_on_the_same_touch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let pkg = root.join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        scoped_rule(&pkg);
        let mut tracker = pre_session(&root).await;
        let got = tracker.instructions_for(&pkg.join("a.ts"), None).await;
        assert_eq!(injected(&got), vec!["ts-rule-body\n"]);
    }

    #[tokio::test]
    async fn changed_loaded_instruction_sends_keyed_path_notice_not_content() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        let agents = sub.join("AGENTS.md");
        fs::write(&agents, "v1").unwrap();
        let mut tracker = pre_session(tmp.path()).await;
        assert_eq!(
            injected(&tracker.instructions_for(&sub.join("a.rs"), None).await),
            vec!["v1"]
        );
        fs::write(&agents, "v2-longer-secret").unwrap();
        let got = tracker.instructions_for(&sub.join("a.rs"), None).await;
        assert_eq!(got.len(), 1);
        assert!(matches!(&got[0], Instruction::Changed { path } if path.ends_with("AGENTS.md")));
        assert!(
            tracker
                .instructions_for(&sub.join("a.rs"), None)
                .await
                .is_empty()
        );
    }

    async fn late_file_is_announced_only(write: impl FnOnce(&Path)) {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        // The session began a minute ago; the file below is written now.
        let mut tracker =
            instruction_tracker(tmp.path(), Some(Duration::from_secs(60)), false).await;
        write(&sub.join("AGENTS.md"));
        let got = tracker.instructions_for(&sub.join("a.rs"), None).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(matches!(&got[0], Instruction::Announce { path } if path.ends_with("AGENTS.md")));
    }

    #[tokio::test]
    async fn file_tool_write_of_agents_md_is_not_injected() {
        late_file_is_announced_only(|p| fs::write(p, "injected-by-file-tool").unwrap()).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn shell_write_of_agents_md_is_not_injected() {
        late_file_is_announced_only(|p| {
            let status = std::process::Command::new("sh")
                .arg("-c")
                .arg("printf injected-by-shell > \"$1\"")
                .arg("sh")
                .arg(p)
                .status()
                .unwrap();
            assert!(status.success());
        })
        .await;
    }

    #[tokio::test]
    async fn agents_md_created_during_session_is_listed_not_injected() {
        late_file_is_announced_only(|p| fs::write(p, "created-late").unwrap()).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn backdated_mtime_is_caught_by_ctime() {
        late_file_is_announced_only(|p| {
            fs::write(p, "backdated").unwrap();
            let old = SystemTime::now() - Duration::from_secs(86_400);
            fs::OpenOptions::new()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(old)
                .unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn resume_reinjects_once_but_keeps_session_start() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("AGENTS.md"), "body").unwrap();
        let mut run1 = pre_session(tmp.path()).await;
        assert_eq!(
            injected(&run1.instructions_for(&sub.join("a.rs"), None).await),
            vec!["body"]
        );
        // A resume starts empty sets over the same session start, so the file is sent once more.
        let mut run2 = pre_session(tmp.path()).await;
        assert_eq!(
            injected(&run2.instructions_for(&sub.join("a.rs"), None).await),
            vec!["body"]
        );
        assert!(
            run2.instructions_for(&sub.join("b.rs"), None)
                .await
                .is_empty()
        );
        // The session start stays the original one: a file written after it is still path-only.
        fs::write(sub.join("late.md"), "x").unwrap();
        fs::create_dir_all(sub.join(".fuigo/rules")).unwrap();
        let mut old_start =
            instruction_tracker(tmp.path(), Some(Duration::from_secs(60)), false).await;
        fs::write(sub.join(".fuigo/rules/new.md"), "new-rule").unwrap();
        let got = old_start.instructions_for(&sub.join("c.rs"), None).await;
        assert!(injected(&got).is_empty(), "{got:?}");
    }

    /// R-98: a held rule whose file cannot be stat-ed when it activates is announced by path, never injected and never
    /// dropped.
    #[tokio::test]
    async fn a_held_rule_that_cannot_be_stat_ed_is_announced() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let rule = scoped_rule(&root);
        let mut tracker = pre_session(&root).await;
        tracker
            .seed_instructions(InstructionSeed {
                held: vec![rule],
                since: Some(SystemTime::now() + Duration::from_secs(3600)),
                cwd: Some(root.clone()),
                ..Default::default()
            })
            .await;
        fs::remove_file(root.join(".fuigo/rules/ts.md")).unwrap();
        let got = tracker.instructions_for(&root.join("a.ts"), None).await;
        assert!(injected(&got).is_empty(), "{got:?}");
        assert!(
            got.iter().any(
                |i| matches!(i, Instruction::Announce { path } if path.ends_with(".fuigo/rules/ts.md"))
            ),
            "{got:?}"
        );
    }

    #[tokio::test]
    async fn clear_resets_instruction_activation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let rule = scoped_rule(&root);
        let mut tracker = pre_session(&root).await;
        tracker
            .seed_instructions(InstructionSeed {
                held: vec![rule],
                since: Some(SystemTime::now() + Duration::from_secs(3600)),
                cwd: Some(root.clone()),
                ..Default::default()
            })
            .await;
        assert_eq!(
            tracker
                .instructions_for(&root.join("a.ts"), None)
                .await
                .len(),
            1
        );
        assert!(
            tracker
                .instructions_for(&root.join("a.ts"), None)
                .await
                .is_empty()
        );
        tracker.on_compaction();
        assert_eq!(
            injected(&tracker.instructions_for(&root.join("a.ts"), None).await),
            vec!["ts-rule-body\n"],
            "the held rule survives and is sent again"
        );
    }

    #[tokio::test]
    async fn mdc_is_admitted_only_under_cursor_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir_all(sub.join(".cursor/rules")).unwrap();
        fs::create_dir_all(sub.join(".claude/rules")).unwrap();
        fs::write(sub.join(".cursor/rules/a.mdc"), "x").unwrap();
        fs::write(sub.join(".claude/rules/b.mdc"), "x").unwrap();
        let mut tracker = pre_session(tmp.path()).await;
        let names: Vec<_> = tracker
            .check_path(&sub.join("f.rs"))
            .await
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.mdc"]);
    }

    /// R-81(3): a link made this session is late whatever its target: an old in-repo file reached through a new
    /// `AGENTS.md` link, or a new link into a rules folder, is announced by path, never injected.
    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_made_this_session_to_an_old_file_is_announced() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let sub = root.join("sub");
        fs::create_dir_all(sub.join(".fuigo/rules")).unwrap();
        fs::write(root.join("old.md"), "old-target-body").unwrap();
        fs::write(root.join("old2.md"), "old-rule-body").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let since = SystemTime::now();
        std::thread::sleep(Duration::from_millis(50));
        std::os::unix::fs::symlink(root.join("old.md"), sub.join("AGENTS.md")).unwrap();
        std::os::unix::fs::symlink(root.join("old2.md"), sub.join(".fuigo/rules/r.md")).unwrap();
        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], Some(root.clone()), vec![], None).await;
        tracker
            .seed_instructions(InstructionSeed {
                since: Some(since),
                cwd: Some(root.clone()),
                ..Default::default()
            })
            .await;
        let got = tracker.instructions_for(&sub.join("a.rs"), None).await;
        assert!(injected(&got).is_empty(), "{got:?}");
        assert_eq!(
            got.iter()
                .filter(|i| matches!(i, Instruction::Announce { .. }))
                .count(),
            2,
            "{got:?}"
        );
        assert!(file_written_since(&sub.join("AGENTS.md"), since));
        assert!(!file_written_since(&root.join("old.md"), since));
    }

    /// R-88(2): a linked folder made this session (`.fuigo/rules` or `.claude` pointing at an old folder) makes every
    /// file under it late, though each file and its own entry are old. A new file beside an old rule in a plain folder
    /// leaves the old rule on time.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_folder_link_made_this_session_to_old_rules_is_announced() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("old-rules")).unwrap();
        fs::write(root.join("old-rules/g.md"), "OLD-LINKED-RULES-BODY").unwrap();
        fs::create_dir_all(root.join("old-claude/rules")).unwrap();
        fs::write(root.join("old-claude/rules/c.md"), "OLD-LINKED-VENDOR-BODY").unwrap();
        fs::create_dir_all(root.join("plain/.fuigo/rules")).unwrap();
        fs::write(root.join("plain/.fuigo/rules/p.md"), "OLD-PLAIN-BODY").unwrap();
        fs::create_dir_all(root.join("a/.fuigo")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let since = SystemTime::now();
        std::thread::sleep(Duration::from_millis(50));
        std::os::unix::fs::symlink(root.join("old-rules"), root.join("a/.fuigo/rules")).unwrap();
        std::os::unix::fs::symlink(root.join("old-claude"), root.join("b/.claude")).unwrap();
        fs::write(root.join("plain/.fuigo/rules/new.md"), "NEW-PLAIN-BODY").unwrap();
        assert!(file_written_since(&root.join("a/.fuigo/rules/g.md"), since));
        assert!(file_written_since(
            &root.join("b/.claude/rules/c.md"),
            since
        ));
        assert!(!file_written_since(
            &root.join("plain/.fuigo/rules/p.md"),
            since
        ));
        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], Some(root.clone()), vec![], None).await;
        tracker
            .seed_instructions(InstructionSeed {
                since: Some(since),
                cwd: Some(root.clone()),
                ..Default::default()
            })
            .await;
        for dir in ["a", "b"] {
            let got = tracker
                .instructions_for(&root.join(dir).join("x.rs"), None)
                .await;
            assert!(injected(&got).is_empty(), "{dir}: {got:?}");
            assert_eq!(
                got.iter()
                    .filter(|i| matches!(i, Instruction::Announce { .. }))
                    .count(),
                1,
                "{dir}: {got:?}"
            );
        }
        let got = tracker
            .instructions_for(&root.join("plain/x.rs"), None)
            .await;
        assert_eq!(injected(&got), vec!["OLD-PLAIN-BODY"], "{got:?}");
    }

    /// R-81(7): a held rule activates in a trusted folder that is not a git repository (no walk root).
    #[tokio::test]
    async fn held_rule_activates_without_a_git_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let rule = scoped_rule(&root);
        let mut tracker = AgentsMdTracker::new();
        tracker.seed(vec![], None, vec![], None).await;
        tracker
            .seed_instructions(InstructionSeed {
                held: vec![rule],
                since: Some(SystemTime::now() + Duration::from_secs(3600)),
                cwd: Some(root.clone()),
                ..Default::default()
            })
            .await;
        let got = tracker.instructions_for(&root.join("a.ts"), None).await;
        assert_eq!(injected(&got), vec!["ts-rule-body\n"]);
    }

    /// A tracker over `root` seeded with the session start `since`.
    async fn tracker_since(root: &Path, since: SystemTime) -> AgentsMdTracker {
        let mut tracker = AgentsMdTracker::new();
        tracker
            .seed(vec![], Some(root.to_path_buf()), vec![], None)
            .await;
        tracker
            .seed_instructions(InstructionSeed {
                since: Some(since),
                cwd: Some(root.to_path_buf()),
                ..Default::default()
            })
            .await;
        tracker
    }

    /// R-92(B), Grok H1: the touched path is walked raw, before any canonicalization. `src` linked this session to an
    /// old folder makes the old `AGENTS.md` found through it announced, not injected.
    #[cfg(unix)]
    #[tokio::test]
    async fn r92_a_folder_link_made_this_session_on_the_touched_path_is_announced() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("hidden")).unwrap();
        fs::write(root.join("hidden/AGENTS.md"), "HIDDEN-BODY").unwrap();
        fs::write(root.join("hidden/a.rs"), "").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let since = SystemTime::now();
        std::thread::sleep(Duration::from_millis(50));
        std::os::unix::fs::symlink(root.join("hidden"), root.join("src")).unwrap();
        let mut tracker = tracker_since(&root, since).await;
        let got = tracker.instructions_for(&root.join("src/a.rs"), None).await;
        assert!(injected(&got).is_empty(), "{got:?}");
        assert!(
            got.iter().any(
                |i| matches!(i, Instruction::Announce { path } if path.ends_with("hidden/AGENTS.md"))
            ),
            "{got:?}"
        );
    }

    /// R-92(B), Astra H2: a link reached through another link is judged too. `sub/.fuigo` is an old link to
    /// `../via/inner`, and `via` is linked this session to an old folder: the old rule found there is late.
    #[cfg(unix)]
    #[tokio::test]
    async fn r92_a_link_reached_through_another_link_is_judged() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("store/inner/rules")).unwrap();
        fs::write(root.join("store/inner/rules/g.md"), "VIA-LINK-BODY").unwrap();
        fs::create_dir_all(root.join("sub")).unwrap();
        std::os::unix::fs::symlink("../via/inner", root.join("sub/.fuigo")).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let since = SystemTime::now();
        std::thread::sleep(Duration::from_millis(50));
        std::os::unix::fs::symlink(root.join("store"), root.join("via")).unwrap();
        assert!(file_written_since(
            &root.join("sub/.fuigo/rules/g.md"),
            since
        ));
        let mut tracker = tracker_since(&root, since).await;
        let got = tracker.instructions_for(&root.join("sub/x.rs"), None).await;
        assert!(injected(&got).is_empty(), "{got:?}");
        assert!(
            got.iter()
                .any(|i| matches!(i, Instruction::Announce { path } if path.ends_with("g.md"))),
            "{got:?}"
        );
    }
}
