//! Git worktree operations: create, list, remove, apply.
//!
//! Lives in the workspace crate so the remote workspace-server can run these operations without pulling in the full shell.
//!
//! Session-aware operations (`resume_session_in_worktree`, `rehydrate_session_in_worktree`, `resolve_session_repo_wide`) stay in the shell.
//! Persistence, auth, and the session registry are client-side; those operations call into this module for the worktree and git parts.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Result;
use fuigo_dirs::contained::PinnedRoot;
use fuigo_fast_worktree::db::RemovalOwner;
use fuigo_fast_worktree::start_record::{
    Entry, SOURCE_MARKER, START_RECORD, Sig, StartRecord, blob_sig, delta_path, dirty_diff,
    read_entry, sig_at,
};
use fuigo_fast_worktree::{BtrfsDelegate, IgnoredFilesMode, WorkingTreeMode, WorktreeBuilder};
use git2::{DiffOptions, Oid, Repository};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

use crate::session::git::{
    GitFileChange, change_type_from_git2_delta, find_git_root_from_path,
    find_main_repo_root_from_path, git_cli,
};

mod identity;
#[cfg(test)]
mod rowsa2_tests;
pub use identity::{WorktreeIdentity, worktree_identity_for_cwd, worktree_identity_in};

// Canonical in fuigo-workspace-types; re-exported for existing paths.
pub use fuigo_workspace_types::rpc::worktree::{
    ApplyFailure, ApplyMode, ApplyWorktreeRequest, ApplyWorktreeResponse, CopiedChangesSummary,
    CreateWorktreeFromWorktreeRequestWire, CreateWorktreeFromWorktreeResponse,
    CreateWorktreeRequest, CreateWorktreeResponse, DirtyStateSummary, FileConflict,
    RemoveWorktreeRequest, RemoveWorktreeResponse, SavedFile, WorktreeCopyMode, WorktreeType,
};

const WORKTREE_LOG: &str = "fuigo_worktree";

/// True when `path` is on a grove FUSE mount.
/// Fast btrfs CoW cannot snapshot FUSE; callers must fall back to a plain git checkout ([`WorktreeType::Git`]).
/// `fusectl` is not a guest mount (never match `/^fuse/` blindly).
pub(crate) fn is_grove_fuse_mount(path: &Path) -> bool {
    if path_looks_like_grove_store(path) {
        return true;
    }
    let abs = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if path_looks_like_grove_store(&abs) {
        return true;
    }
    let Ok(text) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    longest_covering_fstype(&text, &abs).is_some_and(|fstype| {
        let f = fstype.to_ascii_lowercase();
        (f == "fuse" || f.starts_with("fuse.")) && f != "fusectl"
    })
}

fn path_looks_like_grove_store(path: &Path) -> bool {
    path.to_string_lossy().contains("/var/lib/grove/")
}

/// Unescape the octal escapes the kernel writes in `/proc/self/mountinfo` fields: space=`\040`, tab=`\011`, newline=`\012`, backslash=`\134`.
/// Without this a mount point containing a space never matches a real path.
fn unescape_mountinfo_field(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    // Accumulate raw bytes, not `as char`: that mis-maps bytes >= 0x80 to U+0080..U+00FF and splits multi-byte UTF-8
    // Copying verbatim and reassembling once keeps non-ASCII mount points intact for the longest-prefix compare
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 4 <= bytes.len()
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3].is_ascii_digit()
            && let Ok(code) = u8::from_str_radix(&s[i + 1..i + 4], 8)
        {
            out.push(code);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn longest_covering_fstype<'a>(mountinfo: &'a str, path: &Path) -> Option<&'a str> {
    let path_s = path.to_string_lossy();
    let mut best_mp = String::new();
    let mut best_fs: Option<&'a str> = None;
    for line in mountinfo.lines() {
        // Tolerate malformed/blank rows: `continue` (not `?`) so a single bad line cannot abort the whole scan and drop an earlier valid cover
        let mut sides = line.splitn(2, " - ");
        let (Some(left), Some(right)) = (sides.next(), sides.next()) else {
            continue;
        };
        let Some(mp_raw) = left.split_whitespace().nth(4) else {
            continue;
        };
        let Some(fstype) = right.split_whitespace().next() else {
            continue;
        };
        // Mount points are octal-escaped in mountinfo; unescape before comparing.
        let mp = unescape_mountinfo_field(mp_raw);
        let covers = path_s == mp || path_s.starts_with(&format!("{mp}/")) || mp == "/";
        if covers && mp.len() >= best_mp.len() {
            best_mp = mp;
            best_fs = Some(fstype);
        }
    }
    best_fs
}

#[cfg(test)]
mod grove_fuse_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn grove_store_path_is_detected() {
        assert!(path_looks_like_grove_store(Path::new(
            "/var/lib/grove/repos/app/worktree"
        )));
        assert!(!path_looks_like_grove_store(Path::new("/workspace/app")));
    }

    #[test]
    fn mountinfo_prefers_longest_cover_and_skips_unrelated() {
        let info = "\
15 20 0:21 / / rw - ext4 /dev/sda1 rw\n\
25 15 0:47 / /sys/fs/fuse/connections rw - fusectl fusectl rw\n\
36 15 0:52 / /workspace/app rw - fuse.grove grove rw\n";
        assert_eq!(
            longest_covering_fstype(info, Path::new("/workspace/app/src")),
            Some("fuse.grove")
        );
        assert_eq!(
            longest_covering_fstype(info, Path::new("/home")),
            Some("ext4")
        );
    }

    #[test]
    fn mountinfo_unescapes_octal_mount_points() {
        // Mount point with a space is octal-escaped as `\040` in mountinfo.
        let info = "15 20 0:21 / / rw - ext4 /dev/sda1 rw\n\
             36 15 0:52 / /workspace/my\\040app rw - fuse.grove grove rw\n";
        assert_eq!(
            longest_covering_fstype(info, Path::new("/workspace/my app/src")),
            Some("fuse.grove")
        );
    }

    #[test]
    fn mountinfo_skips_malformed_rows_without_aborting() {
        // A blank line and a row with no " - " separator must not abort the scan and drop the valid grove cover that follows
        let info = "15 20 0:21 / / rw - ext4 /dev/sda1 rw\n\
             \n\
             this line has no separator and should be skipped\n\
             36 15 0:52 / /workspace/app rw - fuse.grove grove rw\n";
        assert_eq!(
            longest_covering_fstype(info, Path::new("/workspace/app/src")),
            Some("fuse.grove")
        );
    }

    #[test]
    fn unescape_mountinfo_field_handles_escapes_and_plain() {
        assert_eq!(unescape_mountinfo_field("/a/b"), "/a/b");
        assert_eq!(unescape_mountinfo_field("/a\\040b"), "/a b");
        assert_eq!(unescape_mountinfo_field("/a\\134b"), "/a\\b");
    }

    #[test]
    fn is_grove_fuse_mount_matches_store_layout() {
        assert!(is_grove_fuse_mount(Path::new(
            "/var/lib/grove/repos/app/worktree"
        )));
        assert!(!is_grove_fuse_mount(Path::new("/tmp/not-a-grove-path")));
    }

    #[test]
    fn grove_fuse_without_linked_status_forces_git() {
        let t = resolve_grove_fuse_creation_type(
            Path::new("/var/lib/grove/repos/app/worktree"),
            WorktreeType::Linked,
            false,
            &WorkingTreeMode::CleanAll,
            "s",
        );
        assert_eq!(t, WorktreeType::Git);
        let t = resolve_grove_fuse_creation_type(
            Path::new("/tmp/not-a-grove-path"),
            WorktreeType::Linked,
            true,
            &WorkingTreeMode::CleanAll,
            "s",
        );
        assert_eq!(t, WorktreeType::Linked);
    }

    #[test]
    fn grove_fuse_linked_preserve_keeps_linked_not_git() {
        let src = Path::new("/var/lib/grove/repos/app/worktree");
        assert_eq!(
            resolve_grove_fuse_creation_type_for(
                WorktreeType::Linked,
                true,
                &WorkingTreeMode::PreserveWorkingTree,
                src,
                "s",
            ),
            WorktreeType::Linked
        );
        assert_eq!(
            resolve_grove_fuse_creation_type_for(
                WorktreeType::Linked,
                false,
                &WorkingTreeMode::PreserveWorkingTree,
                src,
                "s",
            ),
            WorktreeType::Git
        );
    }
}

fn enabled_grove_opts() -> fuigo_fast_worktree::NfsWorktreeOpts {
    fuigo_fast_worktree::NfsWorktreeOpts {
        enabled: true,
        ..fuigo_fast_worktree::NfsWorktreeOpts::default()
    }
}

/// Keep GitCheckout for ordinary grove FUSE sources.
/// Linked local-codebase views (confirmed by `source_is_linked_local_view`) stay Linked so CreateWorktree runs.
/// Preserve on a confirmed linked view must not become Git (clean checkout); later layers decline it.
fn resolve_grove_fuse_creation_type(
    source: &Path,
    requested: WorktreeType,
    grove_enabled: bool,
    working_tree: &WorkingTreeMode,
    session_id: &str,
) -> WorktreeType {
    if !is_grove_fuse_mount(source) {
        return requested;
    }
    let linked = grove_enabled
        && fuigo_fast_worktree::source_is_linked_local_view(&enabled_grove_opts(), source);
    resolve_grove_fuse_creation_type_for(requested, linked, working_tree, source, session_id)
}

fn resolve_grove_fuse_creation_type_for(
    requested: WorktreeType,
    linked_confirmed: bool,
    _working_tree: &WorkingTreeMode,
    source: &Path,
    session_id: &str,
) -> WorktreeType {
    if linked_confirmed {
        tracing::info!(
            target: WORKTREE_LOG,
            session_id,
            source = %source.display(),
            "grove linked local-codebase view: using CreateWorktree"
        );
        return requested;
    }
    tracing::info!(
        target: WORKTREE_LOG,
        session_id,
        source = %source.display(),
        "grove FUSE source: disabling fast-worktree CoW, using git checkout"
    );
    WorktreeType::Git
}

/// Map a [`WorktreeType`] to the fast-worktree crate's `CreationMode`.
pub(crate) fn to_creation_mode(t: WorktreeType) -> fuigo_fast_worktree::CreationMode {
    match t {
        WorktreeType::Linked => fuigo_fast_worktree::CreationMode::Linked,
        WorktreeType::Standalone => fuigo_fast_worktree::CreationMode::Standalone,
        WorktreeType::Git => fuigo_fast_worktree::CreationMode::GitCheckout,
    }
}

// ============================================================================
// Btrfs delegate factory
// ============================================================================

/// Process-global factory producing the btrfs delegate, if any.
///
/// The concrete delegate (a privileged snapshot helper used on hosts without `CAP_SYS_ADMIN`) lives in a separate crate.
/// That keeps the proto dependency out of this crate.
/// Binaries that never register a factory use direct btrfs and, failing that, fall through to the copy path.
type BtrfsDelegateFactory = Box<dyn Fn() -> Option<Arc<dyn BtrfsDelegate>> + Send + Sync>;

static BTRFS_DELEGATE_FACTORY: OnceLock<BtrfsDelegateFactory> = OnceLock::new();

/// Register the process-global btrfs delegate factory.
///
/// Call once at startup, before any worktree operation.
/// Subsequent calls are ignored (first registration wins) with a warning.
pub fn set_btrfs_delegate_factory(factory: BtrfsDelegateFactory) {
    if BTRFS_DELEGATE_FACTORY.set(factory).is_err() {
        tracing::warn!("btrfs delegate factory already registered; ignoring");
    }
}

/// Build an `Arc<dyn BtrfsDelegate>` from the registered factory.
///
/// Returns `Some` on rootless hosts (no `CAP_SYS_ADMIN`) when a factory is registered, `None` otherwise.
/// The name predates the factory indirection.
/// The concrete factory still detects the environment (capabilities, helper endpoint, timeouts) on every call.
pub fn btrfs_delegate_from_env() -> Option<Arc<dyn BtrfsDelegate>> {
    BTRFS_DELEGATE_FACTORY.get().and_then(|f| f())
}

fn get_head_commit(repo: &Repository) -> Result<String> {
    let head = repo.head()?;
    let commit = head.peel_to_commit()?;
    Ok(commit.id().to_string())
}

// ============================================================================
// In-progress tracking
// ============================================================================

// Best-effort dedup of duplicate async spawns within one process
// NOT a cross-process lock: in proxy mode `prepare` (hub) and creation (shell) are different processes, so correctness does not depend on it
static WORKTREE_IN_PROGRESS: OnceLock<TokioMutex<HashSet<String>>> = OnceLock::new();

fn worktree_registry() -> &'static TokioMutex<HashSet<String>> {
    WORKTREE_IN_PROGRESS.get_or_init(|| TokioMutex::new(HashSet::new()))
}

pub async fn is_worktree_in_progress(session_id: &str) -> bool {
    worktree_registry().lock().await.contains(session_id)
}

/// Atomically claim `session_id` for an in-flight creation.
/// Returns `true` if the caller won the claim (no prior owner) and `false` if a creation is already in progress.
/// `prepare_*` deliberately only *reads* the marker: a marker set in prepare would never clear in proxy mode, wedging retries.
/// A `prepare` race can therefore spawn two async creators for one session; doing contains and insert under one lock here lets the loser bail.
pub async fn claim_worktree_in_progress(session_id: &str) -> bool {
    worktree_registry()
        .lock()
        .await
        .insert(session_id.to_string())
}

pub async fn mark_worktree_complete(session_id: &str) {
    worktree_registry().lock().await.remove(session_id);
}

// ============================================================================
// Background Copy Infrastructure
// ============================================================================

/// Leaves some cores free for foreground work.
pub const DEFAULT_BG_PARALLELISM: usize = 2;

struct BackgroundCopyTask {
    cancellation_token: CancellationToken,
}

/// Tracks active background copy tasks so they can be cancelled when a worktree is removed.
#[derive(Default, Clone)]
pub struct BackgroundCopyContext {
    tasks: Arc<Mutex<HashMap<String, BackgroundCopyTask>>>,
}

impl BackgroundCopyContext {
    pub fn new() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn register(&self, worktree_path: String, cancellation_token: CancellationToken) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(worktree_path, BackgroundCopyTask { cancellation_token });
    }

    fn unregister(&self, worktree_path: &str) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(worktree_path);
    }

    /// Returns true if a task was cancelled, false if none was running.
    pub fn cancel(&self, worktree_path: &str) -> bool {
        let task = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(worktree_path);

        if let Some(task) = task {
            // Cancel triggers both the tokio::select! branch and the sync copy engine's is_cancelled() check
            task.cancellation_token.cancel();
            true
        } else {
            false
        }
    }
}

/// RAII guard that registers a background copy task on creation and unregisters on drop, even when the task panics or exits early.
pub struct BackgroundCopyGuard {
    worktree_path: String,
    context: BackgroundCopyContext,
}

impl BackgroundCopyGuard {
    pub fn new(
        context: BackgroundCopyContext,
        worktree_path: String,
        cancellation_token: CancellationToken,
    ) -> Self {
        context.register(worktree_path.clone(), cancellation_token);
        Self {
            worktree_path,
            context,
        }
    }
}

impl Drop for BackgroundCopyGuard {
    fn drop(&mut self) {
        self.context.unregister(&self.worktree_path);
    }
}

/// The completion status for a background ignored-files copy. Every per-file
/// problem the copy reported goes to the log; the status itself carries only a
/// count and one notice line, and neither field is serialised when there were
/// no problems.
fn ignored_copy_complete_status(
    session_id: String,
    worktree_path: String,
    report: &fuigo_fast_worktree::CopyReport,
) -> WorktreeStatus {
    for issue in &report.issues {
        tracing::warn!(issue = %issue, worktree = %worktree_path, "background ignored-files copy problem");
    }
    let warning_count = report.issues.len() as u64;
    let notice = report.issues.first().map(|first| {
        let first: String = first.chars().take(100).collect();
        match warning_count {
            1 => format!(
                "Ignored files copied, but 1 file had a copy problem: {first} (details in the log)"
            ),
            n => format!(
                "Ignored files copied, but {n} files had copy problems, first: {first} (details in the log)"
            ),
        }
    });
    WorktreeStatus::IgnoredCopyComplete {
        session_id,
        worktree_path,
        files_copied: report.files_copied,
        dirs_created: report.dirs_created,
        warning_count,
        notice,
    }
}

pub async fn run_background_ignored_copy<N: WorktreeNotificationSender>(
    context: BackgroundCopyContext,
    session_id: String,
    source_path: String,
    worktree_path: String,
    skip_patterns: Vec<String>,
    notifier: N,
) {
    let cancellation_token = CancellationToken::new();

    notifier
        .send_worktree_status(WorktreeStatus::CopyingIgnored {
            session_id: session_id.clone(),
            worktree_path: worktree_path.clone(),
            message: "Copying ignored files in background...".to_string(),
        })
        .await;

    let token_for_copy = cancellation_token.clone();
    let source = fuigo_paths::path_from_key(&source_path);
    let dest = worktree_path.clone();
    let patterns = skip_patterns.clone();

    // Run the copy in a blocking task (copy_ignored_only does blocking I/O)
    let copy_handle = tokio::task::spawn_blocking(move || {
        // The token's is_cancelled() is polled by the sync copy engine.
        let builder = WorktreeBuilder::new(&source, &dest)
            .ignored_files_mode(IgnoredFilesMode::CopyOnly {
                skip_patterns: patterns,
            })
            .parallelism(DEFAULT_BG_PARALLELISM)
            .cancellation_token(token_for_copy.clone());

        let result = builder.copy_ignored_only();

        (result, token_for_copy.is_cancelled())
    });

    // Get abort handle before moving copy_handle into select!
    let abort_handle = copy_handle.abort_handle();

    let copy_result = {
        let _guard =
            BackgroundCopyGuard::new(context, worktree_path.clone(), cancellation_token.clone());

        tokio::select! {
            biased;

            // Biased: cancellation wins immediately; the sync copy engine also sees it via is_cancelled().
            _ = cancellation_token.cancelled() => {
                abort_handle.abort();
                None
            }

            result = copy_handle => Some(result)
        }
    };

    match copy_result {
        Some(Ok((Ok(report), was_cancelled))) => {
            if was_cancelled {
                notifier
                    .send_worktree_status(WorktreeStatus::IgnoredCopyError {
                        session_id,
                        worktree_path,
                        message: "Background copy was cancelled".to_string(),
                        cancelled: true,
                    })
                    .await;
            } else {
                notifier
                    .send_worktree_status(ignored_copy_complete_status(
                        session_id,
                        worktree_path,
                        &report,
                    ))
                    .await;
            }
        }
        Some(Ok((Err(e), _))) => {
            notifier
                .send_worktree_status(WorktreeStatus::IgnoredCopyError {
                    session_id,
                    worktree_path,
                    message: format!("Background copy failed: {}", e),
                    cancelled: false,
                })
                .await;
        }
        Some(Err(e)) => {
            let cancelled = e.is_cancelled();
            notifier
                .send_worktree_status(WorktreeStatus::IgnoredCopyError {
                    session_id,
                    worktree_path,
                    message: if cancelled {
                        "Background copy was cancelled".to_string()
                    } else {
                        format!("Background copy task failed: {}", e)
                    },
                    cancelled,
                })
                .await;
        }
        None => {
            notifier
                .send_worktree_status(WorktreeStatus::IgnoredCopyError {
                    session_id,
                    worktree_path,
                    message: "Background copy was cancelled".to_string(),
                    cancelled: true,
                })
                .await;
        }
    }
}

// ============================================================================
// Request / Response types
// ============================================================================

fn default_copy_mode() -> WorktreeCopyMode {
    WorktreeCopyMode::Dirty
}

pub struct PrepareWorktreeResult {
    pub response: Result<CreateWorktreeResponse>,
    pub spawn_task: bool,
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status")]
pub enum WorktreeStatus {
    // === EXISTING VARIANTS (unchanged for backward compatibility) ===
    #[serde(rename = "progress")]
    Progress {
        #[serde(rename = "sessionId")]
        session_id: String,
        message: String,
    },
    #[serde(rename = "created")]
    Created {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "worktreePath")]
        worktree_path: String,
        commit: String,
        /// Working directory root of the source repo/worktree (via `workdir()`).
        /// Clients strip this prefix from `source_path` to compute the subdirectory offset inside the new worktree.
        #[serde(rename = "sourceGitRoot", skip_serializing_if = "Option::is_none")]
        source_git_root: Option<String>,
        /// Only present when dirty copying is used.
        #[serde(rename = "copiedChanges", skip_serializing_if = "Option::is_none")]
        copied_changes: Option<CopiedChangesSummary>,
    },
    #[serde(rename = "error")]
    Error {
        #[serde(rename = "sessionId")]
        session_id: String,
        message: String,
    },

    // === NEW VARIANTS (additive; old clients ignore unknown status values) ===
    #[serde(rename = "analyzing")]
    Analyzing {
        #[serde(rename = "sessionId")]
        session_id: String,
        message: String,
    },

    #[serde(rename = "sourceInfo")]
    SourceInfo {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "sourceCommit")]
        source_commit: String,
        #[serde(rename = "sourceBranch")]
        source_branch: Option<String>,
        #[serde(rename = "dirtyState")]
        dirty_state: DirtyStateSummary,
    },

    #[serde(rename = "copyingChanges")]
    CopyingChanges {
        #[serde(rename = "sessionId")]
        session_id: String,
        /// Phase: "staged", "modified", "untracked", "deletions"
        phase: String,
        current: u32,
        total: u32,
        #[serde(rename = "currentFile")]
        current_file: Option<String>,
    },

    #[serde(rename = "copyingIgnored")]
    CopyingIgnored {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "worktreePath")]
        worktree_path: String,
        message: String,
    },

    #[serde(rename = "ignoredCopyComplete")]
    IgnoredCopyComplete {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "worktreePath")]
        worktree_path: String,
        #[serde(rename = "filesCopied")]
        files_copied: u64,
        #[serde(rename = "dirsCreated")]
        dirs_created: u64,
        /// Per-file problems the copy hit (it still completed). Omitted when none.
        #[serde(rename = "warningCount", skip_serializing_if = "is_zero_u64")]
        warning_count: u64,
        /// The one user-facing line for those problems. Omitted when none.
        #[serde(skip_serializing_if = "Option::is_none")]
        notice: Option<String>,
    },

    #[serde(rename = "ignoredCopyError")]
    IgnoredCopyError {
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "worktreePath")]
        worktree_path: String,
        message: String,
        cancelled: bool,
    },

    /// Worktree creation was cancelled via the cancellation token.
    /// The partial worktree (if any) has been cleaned up.
    #[serde(rename = "cancelled")]
    Cancelled {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
}

#[async_trait::async_trait]
pub trait WorktreeNotificationSender {
    async fn send_worktree_status(&self, progress: WorktreeStatus);
}

// ============================================================================
// Human-Readable Worktree Naming
// ============================================================================

pub const MAX_LABEL_LEN: usize = 64;
pub const MAX_COLLISION_SUFFIX: u32 = 100;

pub use fuigo_fast_worktree::META_KEY_LABEL;
/// Unlike META_KEY_LABEL, nothing below this crate reads this key from the worktree record.
pub const META_KEY_USER_PROVIDED: &str = "user_provided";

/// Sanitize a user-provided label into a filesystem-safe directory name.
///
/// Lowercases, maps spaces and underscores to hyphens, and strips every other character that is not alphanumeric or a hyphen.
/// Alphanumeric means Unicode letters and digits, so a name such as "café" survives; dots, slashes and punctuation are stripped, so `.` and `..` are impossible.
/// Consecutive hyphens collapse to one, leading and trailing hyphens are trimmed, and the result truncates to [`MAX_LABEL_LEN`] bytes (on a character boundary).
pub fn sanitize_label(name: &str) -> String {
    let lower = name.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    for ch in lower.chars() {
        match ch {
            ' ' | '_' => out.push('-'),
            c if c.is_alphanumeric() || c == '-' => out.push(c),
            _ => {}
        }
    }
    let collapsed = collapse_hyphens(&out);
    let trimmed = collapsed.trim_matches('-');
    if trimmed.is_empty() {
        return String::new();
    }
    truncate_label(trimmed)
}

pub fn collapse_hyphens(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_hyphen = false;
    for ch in s.chars() {
        if ch == '-' {
            if !prev_hyphen {
                out.push('-');
            }
            prev_hyphen = true;
        } else {
            out.push(ch);
            prev_hyphen = false;
        }
    }
    out
}

pub fn truncate_label(s: &str) -> String {
    if s.len() <= MAX_LABEL_LEN {
        return s.to_owned();
    }
    let mut end = MAX_LABEL_LEN;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].trim_end_matches('-').to_owned()
}

/// Generate an automatic label: `YYYY-MM-DD-<uuid_prefix>`.
pub fn auto_label() -> String {
    let date = chrono::Local::now().format("%Y-%m-%d");
    let uuid_hex = uuid::Uuid::new_v4().simple().to_string();
    let short = &uuid_hex[..8];
    format!("{date}-{short}")
}

pub fn derive_worktree_label(user_input: Option<&str>) -> String {
    match user_input {
        Some(name) if !name.trim().is_empty() => {
            let sanitized = sanitize_label(name);
            if sanitized.is_empty() {
                auto_label()
            } else {
                sanitized
            }
        }
        _ => auto_label(),
    }
}

/// Derive a collision-resistant repository slug from the git root path.
///
/// Uses the last 2 path components (skipping home-directory boilerplate and dot-prefixed segments) joined by `-`.
/// Falls back to `"repo"` when no suitable components exist.
pub fn repo_slug(git_root: &Path) -> String {
    let components: Vec<&str> = git_root
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .filter(|s| !s.is_empty() && *s != "home" && *s != "Users" && !s.starts_with('.'))
        .collect();
    if components.is_empty() {
        return "repo".to_owned();
    }
    let take = 2.min(components.len());
    let raw = components[components.len() - take..].join("-");
    let slug = sanitize_label(&raw);
    if slug.is_empty() {
        "repo".to_owned()
    } else {
        slug
    }
}

/// Resolve a worktree directory name, appending a numeric suffix on collision.
///
/// Checks whether `base_dir/label` already exists on disk; if so, tries `label-2`, `label-3`, ... up to [`MAX_COLLISION_SUFFIX`].
pub fn resolve_label_collision(base_dir: &Path, label: &str) -> String {
    let candidate = base_dir.join(label);
    if !candidate.exists() {
        return label.to_owned();
    }
    for i in 2..=MAX_COLLISION_SUFFIX {
        let suffixed = format!("{label}-{i}");
        if !base_dir.join(&suffixed).exists() {
            return suffixed;
        }
    }
    auto_label()
}

/// Whether the user typed a name that yields a usable label.
/// A missing, blank or all-punctuation name is auto-generated instead, so it never counts as typed.
pub fn is_user_typed_label(requested: Option<&str>) -> bool {
    requested.is_some_and(|n| !n.trim().is_empty() && !sanitize_label(n).is_empty())
}

/// Resolve the directory name for a worktree request under `base_dir`.
///
/// A name the user typed that is already taken is refused, naming it, rather than silently becoming `name-2`.
/// "Taken" means the folder exists: a worktree whose folder was deleted by hand leaves its name free to reuse.
/// An auto-generated name keeps the numeric suffix on collision.
pub fn resolve_worktree_dir_name(base_dir: &Path, requested: Option<&str>) -> Result<String> {
    let label = derive_worktree_label(requested);
    if is_user_typed_label(requested) && base_dir.join(&label).exists() {
        let typed = requested.map(str::trim).unwrap_or_default();
        let named = if typed == label {
            format!("'{label}'")
        } else {
            format!("'{typed}' (folder '{label}')")
        };
        anyhow::bail!(
            "A worktree named {named} already exists. Choose a different name, or remove that worktree first."
        );
    }
    Ok(resolve_label_collision(base_dir, &label))
}

// ============================================================================
// Worktree Base Directory Resolution
// ============================================================================

/// Fuigo home for worktree paths: the same resolver as `worktrees.db`, with a `temp_dir()/.fuigo` last resort.
/// This is not fuigo-config's cwd-relative `.fuigo`: worktree paths need an absolute, always-writable anchor that does not move with the process cwd.
fn fuigo_home() -> std::path::PathBuf {
    fuigo_fast_worktree::resolve_fuigo_home()
        .unwrap_or_else(|_| std::env::temp_dir().join(".fuigo"))
}

/// Returns `~/.fuigo/worktrees/<repo_slug>` for the given git root.
pub fn worktree_base_dir(git_root: &Path) -> std::path::PathBuf {
    let slug = repo_slug(git_root);
    fuigo_home().join("worktrees").join(slug)
}

const SUBAGENT_TEMP_WORKTREES: &str = "fuigo-subagent-worktrees";

/// Where a subagent's worktree goes when its repository has no base directory.
pub fn subagent_temp_worktrees() -> std::path::PathBuf {
    std::env::temp_dir().join(SUBAGENT_TEMP_WORKTREES)
}

/// Whether `path` lies where Fuigo makes worktrees for subagents, with every link on the way followed. A stored path
/// must pass this before anything is deleted or written there: commands can write the file it comes from. The last name
/// may be a link, as for a btrfs snapshot: removing a worktree then removes the link.
pub fn is_subagent_worktree_place(path: &Path) -> bool {
    use fuigo_sandbox::real_path;
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let real = real_path(parent).join(name);
    let below = |root: &Path| {
        real.strip_prefix(root)
            .map_or(0, |rest| rest.components().count())
    };
    // `<repo>/<name>`: never a whole folder of worktrees
    below(&real_path(&fuigo_home().join("worktrees"))) > 1
        // Commands can write the temp folder, so a link in place of the folder in it does not count
        || below(&real_path(&std::env::temp_dir()).join(SUBAGENT_TEMP_WORKTREES)) > 0
}

/// Resolves the worktree base directory (`~/.fuigo/worktrees/<repo_name>`)
/// for a given source path, correctly handling fuigo-managed worktrees.
///
/// When `source_path` is already under `~/.fuigo/worktrees/<repo>/...`, the
/// repo name is derived from the directory structure directly.
/// This avoids `find_main_repo_root_from_path`, which misidentifies standalone worktrees as the main repo root.
///
/// For paths outside the fuigo worktree directory, falls back to `find_main_repo_root_from_path` then `worktree_base_dir`.
pub fn worktree_base_dir_for_source(source_path: &Path) -> Result<std::path::PathBuf> {
    let worktrees_dir = fuigo_home().join("worktrees");

    if let Ok(suffix) = source_path.strip_prefix(&worktrees_dir) {
        if let Some(component) = suffix.components().next() {
            Ok(worktrees_dir.join(component))
        } else {
            Ok(worktrees_dir.join("repo"))
        }
    } else {
        let git_root = find_main_repo_root_from_path(source_path)?;
        Ok(worktree_base_dir(&git_root))
    }
}

fn resolve_worktree_path(req: &CreateWorktreeRequest, git_root: &Path) -> Result<String> {
    if let Some(ref path) = req.worktree_path {
        return Ok(path.clone());
    }

    let base = worktree_base_dir(git_root);
    let dir_name = resolve_worktree_dir_name(&base, req.label.as_deref())?;
    Ok(base.join(dir_name).to_string_lossy().to_string())
}

/// Build the label metadata JSON to persist in the worktree DB record.
pub fn build_label_metadata(label: &str, user_provided: bool) -> serde_json::Value {
    serde_json::json!({
        (META_KEY_LABEL): label,
        (META_KEY_USER_PROVIDED): user_provided,
    })
}

/// Extract the label from the resolved worktree path (last path component).
pub fn label_from_path(worktree_path: &str) -> String {
    Path::new(worktree_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Walk up from `cwd` (staying within `~/.fuigo/worktrees/`) to its registered
/// worktree record.
///
/// Shared resolver for [`lookup_worktree_label`] and [`touch_worktree_for_cwd`].
/// Returns the open DB alongside the record so callers can issue follow-up queries.
/// Returns `None` for non-worktree paths (without opening the DB) or when the DB is unavailable.
fn worktree_record_for_cwd(cwd: &str) -> Option<(WorktreeDb, WorktreeRecord)> {
    let worktrees_dir = fuigo_home().join("worktrees");
    let mut path: &Path = &fuigo_paths::path_from_key(cwd);
    if !path.starts_with(&worktrees_dir) {
        return None;
    }
    let db = match open_db() {
        Ok(db) => db,
        Err(e) => {
            // Loud like register_worktree: a broken DB silently disables both label lookup and gc liveness touches
            tracing::warn!(error = %e, "failed to open worktree DB for cwd lookup");
            return None;
        }
    };
    while path.starts_with(&worktrees_dir) && path != worktrees_dir {
        if let Ok(Some(record)) = db.get(&path.to_string_lossy()) {
            return Some((db, record));
        }
        path = path.parent()?;
    }
    None
}

/// The recorded source repo of the fuigo-managed worktree containing `cwd`, if any.
///
/// Thin wrapper over [`worktree_record_for_cwd`] that drops the DB handle;
/// returns `None` (without DB I/O) for paths outside `~/.fuigo/worktrees/`.
pub(crate) fn source_repo_for_cwd(cwd: &str) -> Option<std::path::PathBuf> {
    worktree_record_for_cwd(cwd).map(|(_db, rec)| rec.source_repo)
}

/// u35 t1 (design d2 §2.1-4): the recorded source repository of the Fuigo-managed worktree whose path is EXACTLY
/// `top` (a canonical work-tree root). Read only from the user's absolute Fuigo home (a relative `FUIGO_HOME` reads
/// nothing), opened read-only, and only for a `top` inside that home's `worktrees` directory; a record counts only when
/// its own path canonicalizes to `top` (no lexical ancestor walk: a plain directory under the worktree root, or a
/// folder below a recorded worktree that is its own repository, gets its own key).
pub(crate) fn managed_worktree_source_exact(top: &Path) -> Option<std::path::PathBuf> {
    let home = fuigo_config::user_fuigo_home()?;
    let root = dunce::canonicalize(home.join("worktrees")).ok()?;
    if !top.starts_with(&root) || top == root {
        return None;
    }
    let fuigo_fast_worktree::RegistryOpen::Opened { db, .. } = WorktreeDb::open_read_only(&home)
    else {
        return None;
    };
    let record = db.get(&top.to_string_lossy()).ok()??;
    (dunce::canonicalize(&record.path).ok()?.as_path() == top).then_some(record.source_repo)
}

/// Look up the worktree label for a cwd by querying the worktree DB.
///
/// Resolves the containing worktree via [`worktree_record_for_cwd`], then extracts the `"label"` key from its metadata.
/// Returns `None` for non-worktree paths or when the DB is unavailable.
pub fn lookup_worktree_label(cwd: &str) -> Option<String> {
    let (_db, record) = worktree_record_for_cwd(cwd)?;
    record.label().map(String::from)
}

/// Record activity on the worktree containing `cwd` (best-effort, infallible).
///
/// Updates `last_accessed_at` in the worktree DB so `gc` expires worktrees by last use rather than creation time.
/// Non-worktree paths are a no-op.
pub fn touch_worktree_for_cwd(cwd: &str) {
    if let Some((db, record)) = worktree_record_for_cwd(cwd)
        && let Err(e) = db.touch(&record.id)
    {
        // A failing touch silently degrades expiry back to created_at; leave log evidence without bothering callers
        tracing::debug!(error = %e, id = %record.id, "worktree touch failed");
    }
}

// ============================================================================
// Worktree Lifecycle: Create
// ============================================================================

/// Refuse a ref or typed name that git would parse as an option, before any path is resolved or work started.
pub fn validate_request_operands(git_ref: Option<&str>, label: Option<&str>) -> Result<()> {
    if let Some(git_ref) = git_ref {
        fuigo_fast_worktree::validate_git_ref(git_ref).map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    if let Some(label) = label {
        fuigo_fast_worktree::validate_worktree_name(label).map_err(|e| anyhow::anyhow!("{e}"))?;
    }
    Ok(())
}

pub async fn prepare_worktree_creation(req: &CreateWorktreeRequest) -> PrepareWorktreeResult {
    if let Err(e) = validate_request_operands(req.git_ref.as_deref(), req.label.as_deref()) {
        return PrepareWorktreeResult {
            response: Err(e),
            spawn_task: false,
        };
    }
    let source_path: &Path = &fuigo_paths::path_from_key(&req.source_path);
    let git_root = match find_main_repo_root_from_path(source_path) {
        Ok(root) => root,
        Err(e) => {
            return PrepareWorktreeResult {
                response: Err(anyhow::anyhow!("Invalid source path: {}", e)),
                spawn_task: false,
            };
        }
    };

    let worktree_path = match resolve_worktree_path(req, &git_root) {
        Ok(path) => path,
        Err(e) => {
            return PrepareWorktreeResult {
                response: Err(e),
                spawn_task: false,
            };
        }
    };
    let source_git_root = find_git_root_from_path(source_path)
        .ok()
        .map(|p| fuigo_paths::path_key(&p));

    if is_worktree_in_progress(&req.session_id).await {
        return PrepareWorktreeResult {
            response: Ok(CreateWorktreeResponse::Creating {
                hook_owned: false,
                session_id: req.session_id.clone(),
                worktree_path: worktree_path.clone(),
                source_git_root,
            }),
            spawn_task: false,
        };
    }

    if tokio::fs::metadata(&worktree_path).await.is_ok() {
        let commit = git_cli(Path::new(&worktree_path), &["rev-parse", "HEAD"])
            .await
            .unwrap_or_default();
        return PrepareWorktreeResult {
            response: Ok(CreateWorktreeResponse::Exists {
                hook_owned: false,
                session_id: req.session_id.clone(),
                worktree_path,
                commit,
                source_git_root,
            }),
            spawn_task: false,
        };
    }

    if git_cli(source_path, &["rev-parse", "--git-dir"])
        .await
        .is_err()
    {
        return PrepareWorktreeResult {
            response: Err(anyhow::anyhow!("Not a git repository or worktree")),
            spawn_task: false,
        };
    }

    // Don't set the marker here: in proxy mode the shell never spawns `create_worktree_async`, so a marker set here would never clear
    // A stuck marker wedges every retry in `Creating`
    // The async entrypoint owns it; `prepare` only reads it
    PrepareWorktreeResult {
        response: Ok(CreateWorktreeResponse::Creating {
            hook_owned: false,
            session_id: req.session_id.clone(),
            worktree_path,
            source_git_root,
        }),
        spawn_task: true,
    }
}

pub async fn create_worktree_async<N: WorktreeNotificationSender + Clone + 'static>(
    req: CreateWorktreeRequest,
    notifier: N,
    copy_context: BackgroundCopyContext,
) {
    let session_id = req.session_id.clone();
    // A `prepare` race can spawn two creators for one session (prepare only reads the marker)
    // The loser bails before any work and must not clear the winner's marker
    // The winner's terminal status is keyed by session_id, so a silent return yields exactly one creation and one client notification
    if !claim_worktree_in_progress(&session_id).await {
        return;
    }
    let result = create_worktree_streaming(&req, &notifier).await;
    mark_worktree_complete(&session_id).await;

    let should_copy_ignored_in_background =
        req.copy_ignored_in_background && matches!(&result, WorktreeStatus::Created { .. });

    // send_worktree_status consumes `result`, so copy worktree_path out first
    let worktree_path = if let WorktreeStatus::Created { worktree_path, .. } = &result {
        Some(worktree_path.clone())
    } else {
        None
    };

    notifier.send_worktree_status(result).await;

    // spawn_local because the notifier uses non-Send futures internally.
    if should_copy_ignored_in_background && let Some(worktree_path) = worktree_path {
        let notifier = notifier.clone();
        tokio::task::spawn_local(async move {
            run_background_ignored_copy(
                copy_context,
                session_id,
                req.source_path,
                worktree_path,
                req.ignored_skip_patterns,
                notifier,
            )
            .await;
        });
    }
}

pub async fn create_worktree_streaming<N: WorktreeNotificationSender>(
    req: &CreateWorktreeRequest,
    notifier: &N,
) -> WorktreeStatus {
    let start = std::time::Instant::now();
    let source_path: &Path = &fuigo_paths::path_from_key(&req.source_path);
    let session_id = req.session_id.clone();
    if let Err(e) = validate_request_operands(req.git_ref.as_deref(), req.label.as_deref()) {
        return WorktreeStatus::Error {
            session_id,
            message: e.to_string(),
        };
    }
    let git_root = match find_main_repo_root_from_path(source_path) {
        Ok(root) => root,
        Err(e) => {
            tracing::warn!(
                target: WORKTREE_LOG,
                session_id = %session_id,
                source = %req.source_path,
                error = %e,
                "CREATE_ERROR: invalid source path"
            );
            return WorktreeStatus::Error {
                session_id,
                message: format!("Invalid source path: {}", e),
            };
        }
    };

    let worktree_path_str = match resolve_worktree_path(req, &git_root) {
        Ok(path) => path,
        Err(e) => {
            return WorktreeStatus::Error {
                session_id,
                message: e.to_string(),
            };
        }
    };

    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %session_id,
        source = %req.source_path,
        dest = %worktree_path_str,
        copy_mode = ?req.copy_mode,
        worktree_type = ?req.worktree_type,
        git_ref = req.git_ref.as_deref().unwrap_or("HEAD"),
        "CREATE_START: creating worktree via WorktreeBuilder"
    );

    notifier
        .send_worktree_status(WorktreeStatus::Progress {
            session_id: session_id.clone(),
            message: "Creating worktree with fast CoW copy...".to_string(),
        })
        .await;

    let working_tree_mode = match req.copy_mode {
        WorktreeCopyMode::Dirty => WorkingTreeMode::PreserveWorkingTree,
        WorktreeCopyMode::Clean => WorkingTreeMode::CleanAll,
    };

    // WorktreeBuilder::create() is blocking, so run it on spawn_blocking.
    let source_path = fuigo_paths::path_from_key(&req.source_path);
    let dest_path = worktree_path_str.clone();
    let git_ref = req.git_ref.clone();
    // Determine worktree type; Standalone mode requires the source's .git to be a directory
    // A linked worktree has a `.git` *file* pointing to the main repo; a real repo has a `.git` *directory*.
    let grove_enabled = req.grove_worktree.unwrap_or(false);
    let requested_type = req.worktree_type.unwrap_or(WorktreeType::Linked);
    let requested_type = resolve_grove_fuse_creation_type(
        &fuigo_paths::path_from_key(&req.source_path),
        requested_type,
        grove_enabled,
        &working_tree_mode,
        session_id.as_str(),
    );
    let git_dir_is_directory = fuigo_paths::path_from_key(&req.source_path)
        .join(".git")
        .is_dir();
    let creation_mode = if requested_type == WorktreeType::Standalone {
        if git_dir_is_directory {
            WorktreeType::Standalone
        } else {
            tracing::warn!(
                target: WORKTREE_LOG,
                session_id = %session_id,
                source = %req.source_path,
                requested_type = ?requested_type,
                git_dir_is_directory,
                "WORKTREE_MODE_FALLBACK: standalone requested from linked worktree source; falling back to linked"
            );
            tracing::warn!(
                "Standalone mode requested but source has a .git file (linked worktree), \
                 falling back to Linked mode"
            );
            WorktreeType::Linked
        }
    } else {
        requested_type
    };
    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %session_id,
        source = %req.source_path,
        requested_type = ?requested_type,
        final_creation_mode = ?creation_mode,
        git_dir_is_directory,
        git_ref = req.git_ref.as_deref().unwrap_or("HEAD"),
        "WORKTREE_MODE_RESOLVED: create worktree creation mode"
    );
    let session_id_for_builder = session_id.clone();
    let btrfs_delegate = btrfs_delegate_from_env();
    let user_provided_label =
        req.worktree_path.is_none() && is_user_typed_label(req.label.as_deref());
    let label_for_meta = label_from_path(&worktree_path_str);
    let label_metadata = build_label_metadata(&label_for_meta, user_provided_label);
    let report = match tokio::task::spawn_blocking(move || {
        let mut builder = WorktreeBuilder::new(&source_path, &dest_path)
            .working_tree_mode(working_tree_mode)
            .ignored_files_mode(IgnoredFilesMode::Skip)
            .creation_mode(to_creation_mode(creation_mode))
            .worktree_kind(fuigo_fast_worktree::WorktreeKind::Session)
            .session_id(session_id_for_builder)
            .metadata(label_metadata);

        if let Some(ref git_ref) = git_ref {
            builder = builder.git_ref(git_ref);
        }

        // Wire up btrfs delegate for rootless snapshot support.
        if let Some(delegate) = btrfs_delegate {
            builder = builder.btrfs_delegate(delegate);
        }
        if grove_enabled {
            builder = builder.grove_worktree(enabled_grove_opts());
        }

        builder.create()
    })
    .await
    {
        Ok(Ok(report)) => report,
        Ok(Err(e)) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            tracing::warn!(
                target: WORKTREE_LOG,
                session_id = %session_id,
                dest = %worktree_path_str,
                elapsed_ms,
                error = %e,
                "CREATE_ERROR: WorktreeBuilder::create failed"
            );
            return WorktreeStatus::Error {
                session_id,
                message: format!("Worktree creation failed: {}", e),
            };
        }
        Err(e) => {
            let elapsed_ms = start.elapsed().as_millis() as u64;
            tracing::warn!(
                target: WORKTREE_LOG,
                session_id = %session_id,
                dest = %worktree_path_str,
                elapsed_ms,
                error = %e,
                "CREATE_PANIC: WorktreeBuilder task panicked"
            );
            return WorktreeStatus::Error {
                session_id,
                message: format!("Worktree creation task failed: {}", e),
            };
        }
    };

    let (dirty_modified, dirty_untracked, dirty_deleted) =
        if req.copy_mode == WorktreeCopyMode::Dirty {
            report
                .unignored_copy
                .dirty_files
                .as_ref()
                .map(|d| {
                    (
                        d.modified_files as u32,
                        d.untracked_files as u32,
                        d.deleted_files as u32,
                    )
                })
                .unwrap_or((0, 0, 0))
        } else {
            (0, 0, 0)
        };

    let mut warnings = report.unignored_copy.issues;
    let ignored_files_copied = if let Some(ignored) = report.ignored_copy {
        warnings.extend(ignored.issues);
        ignored.files_copied as u32
    } else {
        0
    };

    let copied_changes = CopiedChangesSummary {
        staged_copied: report.unignored_copy.files_copied as u32,
        modified_copied: dirty_modified,
        untracked_copied: ignored_files_copied + dirty_untracked,
        deletions_applied: dirty_deleted,
        warnings,
    };

    let absolute_path = report.worktree_path.to_string_lossy().to_string();

    let elapsed_ms = start.elapsed().as_millis() as u64;
    tracing::debug!(
        session_id = %req.session_id,
        path = %absolute_path,
        commit = %report.commit,
        copy_mode = ?req.copy_mode,
        files_copied = copied_changes.staged_copied,
        elapsed = ?start.elapsed(),
        "fast worktree created"
    );
    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %req.session_id,
        path = %absolute_path,
        commit = %report.commit,
        copy_mode = ?req.copy_mode,
        files_copied = copied_changes.staged_copied,
        modified_copied = copied_changes.modified_copied,
        untracked_copied = copied_changes.untracked_copied,
        deletions_applied = copied_changes.deletions_applied,
        elapsed_ms,
        "CREATE_OK: worktree created successfully"
    );

    // source_path was moved into the spawn_blocking closure above.
    let source_git_root = find_git_root_from_path(&fuigo_paths::path_from_key(&req.source_path))
        .ok()
        .map(|p| fuigo_paths::path_key(&p));

    WorktreeStatus::Created {
        session_id: req.session_id.clone(),
        worktree_path: absolute_path,
        commit: report.commit,
        source_git_root,
        copied_changes: Some(copied_changes),
    }
}

// ============================================================================
// Remove Worktree
// ============================================================================

/// Why `grok worktree rm <path>` must not remove `path`, or `None` when it may go ahead.
///
/// Refused whatever `force` says (it overrides busy and dirty, never what the path is):
/// a `.git` folder or anything inside one, a git repository (a main working tree or a bare repo: a linked worktree's
/// `.git` is a file), and any directory Fuigo did not create (neither recorded in the worktree database nor under
/// its managed worktree directories). Without `force` it is also refused while in use (a process runs inside it, or the
/// session that created it is alive) and while it holds uncommitted changes.
///
/// Blocking: reads the filesystem and the process table.
pub(crate) fn removal_refusal(
    path: &Path,
    force: bool,
    record: Option<&WorktreeRecord>,
    fuigo_home: &Path,
) -> Option<String> {
    let shown = path.display();
    let exists = std::fs::symlink_metadata(path).is_ok();
    let canonical = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if canonical
        .components()
        .any(|part| part.as_os_str() == ".git")
    {
        return Some(format!(
            "{shown} is a .git folder or inside one; refusing to remove it"
        ));
    }
    if exists {
        if record.is_some_and(|record| record.workflow_copy_replaced(path)) {
            return Some(format!(
                "{shown}: the folder there is not the one Fuigo made; refusing to remove it"
            ));
        }
        let git_entry = canonical.join(".git");
        let bare = canonical.join("HEAD").is_file()
            && canonical.join("objects").is_dir()
            && canonical.join("refs").is_dir();
        // A standalone copy has a `.git` folder of its own: Fuigo's record of it, at this very path and in its own
        // folder, is what tells it from a repository of the user's.
        let own_copy =
            record.is_some_and(|r| {
                r.path == canonical && r.source_repo != canonical && r.is_original_copy()
            }) && fuigo_fast_worktree::path_under_managed_worktree_roots(&canonical, fuigo_home);
        if bare || (git_entry.is_dir() && !own_copy) {
            return Some(format!(
                "{shown} is a git repository, not a linked worktree; refusing to remove it"
            ));
        }
    }
    if record.is_none()
        && !fuigo_fast_worktree::path_under_managed_worktree_roots(&canonical, fuigo_home)
    {
        return Some(format!(
            "{shown} is not a worktree Fuigo created; refusing to remove it"
        ));
    }
    if force || !exists {
        return None;
    }
    if let Some(busy) = fuigo_fast_worktree::worktree_in_use(&canonical, record) {
        let detail = match busy {
            fuigo_fast_worktree::InUse::Process => {
                "a running process has its working directory inside it".to_owned()
            }
            fuigo_fast_worktree::InUse::Creator(pid) => {
                format!("the session that created it is still running (pid {pid})")
            }
            fuigo_fast_worktree::InUse::Unknown => {
                "whether a process is using it could not be checked".to_owned()
            }
        };
        return Some(format!(
            "{shown} is in use: {detail}. Stop what is using it, or pass --force to remove it anyway"
        ));
    }
    if let Ok(repo) = Repository::open(&canonical) {
        let mut options = git2::StatusOptions::new();
        options.include_untracked(true).include_ignored(false);
        match repo.statuses(Some(&mut options)) {
            Ok(statuses) if statuses.is_empty() => {}
            Ok(_) => {
                return Some(format!(
                    "{shown} has uncommitted changes. Commit or discard them, or pass --force to remove it anyway"
                ));
            }
            Err(_) => {
                return Some(format!(
                    "{shown}: could not check for uncommitted changes. Pass --force to remove it anyway"
                ));
            }
        }
    }
    None
}

pub fn hook_removal_notice(path: &Path) -> String {
    format!(
        "Fuigo did not delete {}; a WorktreeCreate hook made it. Remove it yourself, or add a WorktreeRemove hook.",
        path.display()
    )
}

pub fn resolve_remove_worktree(
    req: &RemoveWorktreeRequest,
) -> Result<(String, Option<RemovalOwner>)> {
    let (path, db) = match (&req.worktree_path, &req.id_or_path) {
        (Some(_), Some(_)) => {
            anyhow::bail!("exactly one of worktreePath or idOrPath must be set, not both")
        }
        (Some(path), None) => (path, open_db().ok()),
        (None, Some(id)) => {
            let db = open_db()?;
            if !id.contains('/') {
                // A stale candidate id must never fall back to a label or a relative path.
                let candidate_id = id
                    .strip_prefix("candidate-")
                    .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok());
                let record = if candidate_id {
                    db.get_by_id(id)?
                } else {
                    db.get(id)?
                };
                if let Some(record) = record {
                    return Ok((
                        record.path.display().to_string(),
                        Some(RemovalOwner::Ordinary(record)),
                    ));
                }
                anyhow::ensure!(!candidate_id, "worktree not found: {id}");
            }
            (id, Some(db))
        }
        (None, None) => anyhow::bail!("either worktreePath or idOrPath must be set"),
    };
    let owner = match db {
        Some(db) => db.worktree_for_removal(Path::new(path))?,
        None => None,
    };
    let resolved = match &owner {
        Some(RemovalOwner::Ordinary(record)) => req
            .worktree_path
            .clone()
            .unwrap_or_else(|| record.path.display().to_string()),
        Some(RemovalOwner::Hook(record)) => record.path.display().to_string(),
        None => {
            anyhow::ensure!(
                req.worktree_path.is_some() || Path::new(path).exists(),
                "worktree not found: {path}"
            );
            path.clone()
        }
    };
    Ok((resolved, owner))
}

pub async fn remove_worktree(
    req: &RemoveWorktreeRequest,
    copy_context: &BackgroundCopyContext,
) -> Result<RemoveWorktreeResponse> {
    let request = req.clone();
    let (resolved, owner) = tokio::task::spawn_blocking(move || resolve_remove_worktree(&request))
        .await
        .map_err(|e| anyhow::anyhow!("worktree lookup failed: {e}"))??;
    let worktree_path = Path::new(&resolved);
    let record = match owner {
        Some(RemovalOwner::Hook(owner)) => anyhow::bail!("{}", hook_removal_notice(&owner.path)),
        Some(RemovalOwner::Ordinary(record)) => Some(record),
        None => None,
    };
    let hand_deleted_source_repo: Option<std::path::PathBuf>;

    {
        let guarded = worktree_path.to_path_buf();
        let force = req.force;
        let (refusal, source_repo) = tokio::task::spawn_blocking(move || {
            let refusal = removal_refusal(&guarded, force, record.as_ref(), &fuigo_home());
            // Only a folder that is already gone needs its git registration cleared by hand.
            let source_repo = record
                .filter(|_| std::fs::symlink_metadata(&guarded).is_err())
                .map(|r| r.source_repo);
            (refusal, source_repo)
        })
        .await
        .map_err(|e| anyhow::anyhow!("worktree removal check failed: {e}"))?;
        hand_deleted_source_repo = source_repo;
        if let Some(reason) = refusal {
            tracing::warn!(target: WORKTREE_LOG, path = %resolved, %reason, "REMOVE_REFUSED");
            anyhow::bail!("{reason}");
        }
    }

    tracing::info!(
        target: WORKTREE_LOG,
        path = %resolved,
        force = req.force,
        dry_run = req.dry_run,
        "REMOVE_START: removing worktree"
    );

    // jj workspace: detect by .jj/repo and route to jj-specific cleanup.
    if worktree_path.join(".jj").join("repo").exists() {
        if req.dry_run {
            return Ok(RemoveWorktreeResponse {
                removed: false,
                resolved_path: Some(resolved),
            });
        }
        tracing::info!(target: WORKTREE_LOG, path = %resolved, "REMOVE_JJ: using jj workspace forget + rm");
        remove_jj_workspace(&resolved).await?;
        return Ok(RemoveWorktreeResponse {
            removed: true,
            resolved_path: Some(resolved),
        });
    }

    if req.dry_run {
        return Ok(RemoveWorktreeResponse {
            removed: false,
            resolved_path: Some(resolved),
        });
    }

    let remove_start = std::time::Instant::now();

    let was_copying = copy_context.cancel(&resolved);
    if was_copying {
        tracing::info!(
            target: WORKTREE_LOG,
            path = %resolved,
            "REMOVE_CANCEL_BG_COPY: cancelled background ignored file copy"
        );
    }

    let wt_path = worktree_path.to_path_buf();
    let force = req.force;

    // The btrfs delegate is used only as a fallback when a direct btrfs op fails (rootless hosts lack CAP_SYS_ADMIN for direct subvolume ops)
    let delegate = btrfs_delegate_from_env();
    match tokio::task::spawn_blocking(move || {
        fuigo_fast_worktree::remove_worktree_with_delegate(&wt_path, delegate)
    })
    .await
    {
        Ok(Ok(report)) => {
            let elapsed_ms = remove_start.elapsed().as_millis() as u64;
            if report.used_btrfs_delete {
                tracing::info!(
                    worktree_path = %resolved,
                    unmounted_bind = report.unmounted_bind,
                    "Worktree removed via btrfs subvolume delete (O(1))"
                );
            }
            tracing::info!(
                target: WORKTREE_LOG,
                path = %resolved,
                elapsed_ms,
                used_btrfs = report.used_btrfs_delete,
                "REMOVE_OK: worktree removed successfully"
            );
            if let Some(source_repo) = hand_deleted_source_repo.filter(|r| r.is_dir()) {
                // The folder was deleted by hand, so git still lists it: forget it, or the path and branch stay claimed.
                let gone = worktree_path.to_path_buf();
                let _ = tokio::task::spawn_blocking(move || {
                    fuigo_fast_worktree::remove_stale_worktree_registration(&source_repo, &gone)
                })
                .await;
            }
            Ok(RemoveWorktreeResponse {
                removed: true,
                resolved_path: Some(resolved),
            })
        }
        Ok(Err(e)) => {
            // Git would retry a blocked Windows deletion without checking file sharing.
            if force && !cfg!(windows) {
                tracing::info!(
                    target: WORKTREE_LOG,
                    path = %resolved,
                    error = %e,
                    "REMOVE_FAST_FAILED: trying git worktree remove --force"
                );
                let git_root = find_main_repo_root_from_path(worktree_path)?;
                git_cli(&git_root, &["worktree", "remove", "--force", &resolved]).await?;
                let elapsed_ms = remove_start.elapsed().as_millis() as u64;
                tracing::info!(
                    target: WORKTREE_LOG,
                    path = %resolved,
                    elapsed_ms,
                    "REMOVE_OK_FORCE: worktree removed via git CLI --force"
                );
                Ok(RemoveWorktreeResponse {
                    removed: true,
                    resolved_path: Some(resolved),
                })
            } else {
                let elapsed_ms = remove_start.elapsed().as_millis() as u64;
                tracing::warn!(
                    target: WORKTREE_LOG,
                    path = %resolved,
                    elapsed_ms,
                    error = %e,
                    "REMOVE_ERROR: fast remove failed"
                );
                Err(e)
            }
        }
        Err(e) => {
            let elapsed_ms = remove_start.elapsed().as_millis() as u64;
            tracing::warn!(
                target: WORKTREE_LOG,
                path = %resolved,
                elapsed_ms,
                error = %e,
                "REMOVE_PANIC: remove_worktree task panicked"
            );
            Err(anyhow::anyhow!("remove_worktree task failed: {}", e))
        }
    }
}

/// Recreate a disposed subagent worktree at `dest` from `snapshot_ref`, using the durable snapshot stored in `source_repo`.
/// `session_id` tags the re-registered DB record, matching the create path.
/// Returns the rehydrated worktree path.
pub async fn rehydrate_subagent_worktree(
    dest: &Path,
    source_repo: &Path,
    snapshot_ref: &str,
    session_id: Option<&str>,
) -> Result<std::path::PathBuf> {
    let dest = dest.to_path_buf();
    let source_repo = source_repo.to_path_buf();
    let snapshot_ref = snapshot_ref.to_string();
    let session_id = session_id.map(str::to_owned);
    let report = tokio::task::spawn_blocking(move || {
        fuigo_fast_worktree::rehydrate_worktree_from_ref(
            &dest,
            &source_repo,
            &snapshot_ref,
            session_id.as_deref(),
        )
    })
    .await
    .map_err(|e| anyhow::anyhow!("rehydrate_subagent_worktree task failed: {e}"))??;
    Ok(report.worktree_path)
}

/// Snapshot a subagent worktree's working state into `ref_name` and make it durable in `source_repo`.
/// Returns the ref name to persist as `snapshot_ref`.
/// Does NOT touch the directory: the caller persists the ref FIRST, then removes the worktree via [`remove_subagent_worktree`].
/// That way a failed (or not-yet-persisted) removal never strands a snapshot the resume path can't find.
///
/// Standalone worktrees keep the snapshot in their own `.git`, which is destroyed on removal.
/// After capture, the snapshot is transferred into `source_repo` (which survives the worktree) and verified to resolve there before returning `Ok`.
pub async fn snapshot_subagent_worktree(
    worktree_path: &Path,
    source_repo: &Path,
    ref_name: &str,
) -> Result<String> {
    let worktree_path = worktree_path.to_path_buf();
    let source_repo = source_repo.to_path_buf();
    let ref_name = ref_name.to_string();
    tokio::task::spawn_blocking(move || -> Result<String> {
        let message = format!("subagent worktree snapshot {ref_name}");
        // Capture into the worktree's git, then make it durable in the source repo (and verify) so it survives the worktree's deletion
        fuigo_fast_worktree::snapshot_worktree_to_ref(&worktree_path, &ref_name, &message)?;
        fuigo_fast_worktree::transfer_snapshot_to_repo(&worktree_path, &source_repo, &ref_name)?;
        Ok(ref_name)
    })
    .await
    .map_err(|e| anyhow::anyhow!("snapshot_subagent_worktree task failed: {e}"))?
}

/// Remove a subagent worktree directory.
/// Call only AFTER [`snapshot_subagent_worktree`] succeeded and its ref was persisted.
/// A removal failure is then safe to treat as best-effort: the durable ref already backs resume.
pub async fn remove_subagent_worktree(worktree_path: &Path) -> Result<()> {
    let worktree_path = worktree_path.to_path_buf();
    // On rootless hosts the snapshot delete needs the privileged helper; without the delegate the btrfs delete hits EPERM and the snapshot leaks
    let delegate = btrfs_delegate_from_env();
    tokio::task::spawn_blocking(move || {
        fuigo_fast_worktree::remove_worktree_with_delegate(&worktree_path, delegate)
    })
    .await
    .map_err(|e| anyhow::anyhow!("remove_subagent_worktree task failed: {e}"))??;
    Ok(())
}

/// Test-only thin wrapper: snapshot then remove.
/// NOT for production use: the completion path drives [`snapshot_subagent_worktree`] and [`remove_subagent_worktree`] separately.
/// It persists the ref between the two steps; removing without persisting first is a crash-safety footgun.
#[cfg(test)]
async fn snapshot_and_remove_subagent_worktree(
    worktree_path: &Path,
    source_repo: &Path,
    ref_name: &str,
) -> Result<String> {
    let snapshot_ref = snapshot_subagent_worktree(worktree_path, source_repo, ref_name).await?;
    remove_subagent_worktree(worktree_path).await?;
    Ok(snapshot_ref)
}

// ============================================================================
// Create Worktree from Existing Worktree (Fork Flow)
// ============================================================================

/// Used during session forking to create a copy of another worktree's state.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateWorktreeFromWorktreeRequest {
    pub source_worktree_path: String,
    /// Session ID for the new worktree (client-provided optimistic ID)
    pub new_session_id: String,
    /// Copy mode: "clean" or "dirty" (default: "dirty")
    #[serde(default = "default_copy_mode")]
    pub copy_mode: WorktreeCopyMode,
    /// Git ref (branch, tag, or commit SHA) to checkout in the worktree.
    /// If not specified, defaults to HEAD of the source worktree.
    #[serde(default)]
    pub git_ref: Option<String>,
    /// Worktree creation type: "linked", "standalone", or "git".
    /// If not specified, the agent's config default will be used.
    #[serde(default)]
    pub worktree_type: Option<WorktreeType>,
    /// Human-readable label for the worktree directory name.
    /// When absent, an automatic `YYYY-MM-DD-<uuid>` label is generated.
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default, alias = "nfsWorktree", alias = "nfs_worktree")]
    pub grove_worktree: Option<bool>,
    /// When tripped, the file copy is aborted mid-flight and the partial worktree is cleaned up.
    #[serde(skip)]
    pub cancellation_token: Option<tokio_util::sync::CancellationToken>,
    /// Destination path pinned by `prepare_worktree_from_worktree` so the async creation reuses the same directory returned to the client.
    #[serde(skip)]
    pub resolved_dest_path: Option<String>,
}

impl CreateWorktreeFromWorktreeRequest {
    /// Project onto the lean wire request, dropping the two `#[serde(skip)]` runtime-only fields.
    /// Consumes `self` so the owned string fields move instead of cloning.
    pub fn into_wire(self) -> CreateWorktreeFromWorktreeRequestWire {
        CreateWorktreeFromWorktreeRequestWire {
            source_worktree_path: self.source_worktree_path,
            new_session_id: self.new_session_id,
            copy_mode: self.copy_mode,
            git_ref: self.git_ref,
            worktree_type: self.worktree_type,
            label: self.label,
            grove_worktree: self.grove_worktree,
        }
    }
}

impl From<CreateWorktreeFromWorktreeRequestWire> for CreateWorktreeFromWorktreeRequest {
    fn from(w: CreateWorktreeFromWorktreeRequestWire) -> Self {
        Self {
            source_worktree_path: w.source_worktree_path,
            new_session_id: w.new_session_id,
            copy_mode: w.copy_mode,
            git_ref: w.git_ref,
            worktree_type: w.worktree_type,
            label: w.label,
            grove_worktree: w.grove_worktree,
            // Runtime-only fields, never on the wire.
            cancellation_token: None,
            resolved_dest_path: None,
        }
    }
}

/// Resolve the target worktree path for a fork operation.
///
/// When the source path is already inside `~/.fuigo/worktrees/<repo>/`, the
/// repo name is derived from the directory structure rather than calling `find_main_repo_root_from_path`
/// (which would return the standalone worktree root itself, causing nested paths).
fn resolve_fork_worktree_path(
    source_worktree_path: &Path,
    _new_session_id: &str,
    label: Option<&str>,
) -> Result<String> {
    let base = worktree_base_dir_for_source(source_worktree_path)?;
    let dir_name = resolve_worktree_dir_name(&base, label)?;
    Ok(base.join(dir_name).to_string_lossy().into_owned())
}

/// Prepare for creating a worktree from another worktree (fork flow).
pub async fn prepare_worktree_from_worktree(
    req: &CreateWorktreeFromWorktreeRequest,
) -> PrepareWorktreeResult {
    if let Err(e) = validate_request_operands(req.git_ref.as_deref(), req.label.as_deref()) {
        return PrepareWorktreeResult {
            response: Err(e),
            spawn_task: false,
        };
    }
    let source_path: &Path = &fuigo_paths::path_from_key(&req.source_worktree_path);

    if git_cli(source_path, &["rev-parse", "--git-dir"])
        .await
        .is_err()
    {
        return PrepareWorktreeResult {
            response: Err(anyhow::anyhow!(
                "Source path is not a valid git repository or worktree: {}",
                req.source_worktree_path
            )),
            spawn_task: false,
        };
    }

    let worktree_path =
        match resolve_fork_worktree_path(source_path, &req.new_session_id, req.label.as_deref()) {
            Ok(path) => path,
            Err(e) => {
                return PrepareWorktreeResult {
                    response: Err(anyhow::anyhow!("Failed to resolve worktree path: {}", e)),
                    spawn_task: false,
                };
            }
        };

    let git_root_str = find_git_root_from_path(source_path)
        .ok()
        .map(|p| fuigo_paths::path_key(&p));

    if is_worktree_in_progress(&req.new_session_id).await {
        return PrepareWorktreeResult {
            response: Ok(CreateWorktreeResponse::Creating {
                hook_owned: false,
                session_id: req.new_session_id.clone(),
                worktree_path: worktree_path.clone(),
                source_git_root: git_root_str,
            }),
            spawn_task: false,
        };
    }

    if tokio::fs::metadata(&worktree_path).await.is_ok() {
        let commit = git_cli(Path::new(&worktree_path), &["rev-parse", "HEAD"])
            .await
            .unwrap_or_default();
        return PrepareWorktreeResult {
            response: Ok(CreateWorktreeResponse::Exists {
                hook_owned: false,
                session_id: req.new_session_id.clone(),
                worktree_path,
                commit,
                source_git_root: git_root_str,
            }),
            spawn_task: false,
        };
    }

    // Don't set the marker here: in proxy mode the shell never spawns `create_worktree_from_worktree_async`, so a marker set here would never clear
    // A stuck marker wedges the session
    // The async entrypoint owns it; `prepare` only reads it
    PrepareWorktreeResult {
        response: Ok(CreateWorktreeResponse::Creating {
            hook_owned: false,
            session_id: req.new_session_id.clone(),
            worktree_path,
            source_git_root: git_root_str,
        }),
        spawn_task: true,
    }
}

/// Create a worktree from another worktree asynchronously (fork flow).
/// Sends progress notifications through the notifier and final status when complete.
pub async fn create_worktree_from_worktree_async<N: WorktreeNotificationSender>(
    mut req: CreateWorktreeFromWorktreeRequest,
    notifier: N,
) {
    let session_id = req.new_session_id.clone();
    // See create_worktree_async: dedup concurrent fork creators via the atomic claim so the loser bails without clearing the winner's marker
    if !claim_worktree_in_progress(&session_id).await {
        return;
    }
    let pinned_path = req.resolved_dest_path.take();
    let result = create_worktree_from_worktree_streaming(&req, &notifier, pinned_path).await;
    mark_worktree_complete(&session_id).await;
    notifier.send_worktree_status(result).await;
}

/// Best-effort removal of a partially-created worktree on a cancelled fork.
///
/// Runs the blocking delegate-aware removal off the reactor; failures are logged rather than swallowed so a leaked snapshot stays visible.
async fn cleanup_cancelled_worktree(worktree_path: &str) {
    let path = std::path::PathBuf::from(worktree_path);
    let delegate = btrfs_delegate_from_env();
    match tokio::task::spawn_blocking(move || {
        fuigo_fast_worktree::remove_worktree_with_delegate(&path, delegate)
    })
    .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => tracing::warn!(
            target: WORKTREE_LOG,
            path = %worktree_path,
            error = %e,
            "FORK_CANCEL_CLEANUP_FAIL: failed to remove cancelled worktree"
        ),
        Err(e) => tracing::warn!(
            target: WORKTREE_LOG,
            path = %worktree_path,
            error = %e,
            "FORK_CANCEL_CLEANUP_PANIC: cancelled worktree removal task panicked"
        ),
    }
}

pub async fn create_worktree_from_worktree_streaming<N: WorktreeNotificationSender>(
    req: &CreateWorktreeFromWorktreeRequest,
    notifier: &N,
    pinned_dest_path: Option<String>,
) -> WorktreeStatus {
    let start = std::time::Instant::now();
    let source_path: &Path = &fuigo_paths::path_from_key(&req.source_worktree_path);
    let session_id = req.new_session_id.clone();
    if let Err(e) = validate_request_operands(req.git_ref.as_deref(), req.label.as_deref()) {
        return WorktreeStatus::Error {
            session_id,
            message: e.to_string(),
        };
    }

    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %session_id,
        source = %req.source_worktree_path,
        copy_mode = ?req.copy_mode,
        worktree_type = ?req.worktree_type,
        git_ref = req.git_ref.as_deref().unwrap_or("HEAD"),
        has_cancel_token = req.cancellation_token.is_some(),
        "FORK_START: creating worktree from existing worktree"
    );

    let git_root = find_git_root_from_path(source_path).ok();

    let worktree_path_str = if let Some(resolved) = pinned_dest_path {
        resolved
    } else {
        match resolve_fork_worktree_path(source_path, &req.new_session_id, req.label.as_deref()) {
            Ok(path) => path,
            Err(e) => {
                return WorktreeStatus::Error {
                    session_id,
                    message: format!("Failed to resolve worktree path: {}", e),
                };
            }
        }
    };

    notifier
        .send_worktree_status(WorktreeStatus::Analyzing {
            session_id: session_id.clone(),
            message: "Analyzing source worktree for fork...".to_string(),
        })
        .await;

    notifier
        .send_worktree_status(WorktreeStatus::Progress {
            session_id: session_id.clone(),
            message: "Creating forked worktree with fast CoW copy...".to_string(),
        })
        .await;

    let working_tree_mode = match req.copy_mode {
        WorktreeCopyMode::Dirty => WorkingTreeMode::PreserveWorkingTree,
        WorktreeCopyMode::Clean => WorkingTreeMode::CleanAll,
    };

    let source_worktree_path = fuigo_paths::path_from_key(&req.source_worktree_path);
    let dest_path = worktree_path_str.clone();
    let git_ref = req.git_ref.clone();
    let cancel_token = req.cancellation_token.clone();
    // Determine worktree type; Standalone mode requires the source's .git to be a directory
    let requested_type = req.worktree_type.unwrap_or(WorktreeType::Linked);
    let git_dir_is_directory = fuigo_paths::path_from_key(&req.source_worktree_path)
        .join(".git")
        .is_dir();
    let creation_mode = if requested_type == WorktreeType::Standalone {
        if git_dir_is_directory {
            WorktreeType::Standalone
        } else {
            tracing::warn!(
                target: WORKTREE_LOG,
                session_id = %session_id,
                source = %req.source_worktree_path,
                requested_type = ?requested_type,
                git_dir_is_directory,
                "WORKTREE_MODE_FALLBACK: standalone requested from linked worktree source; falling back to linked"
            );
            tracing::warn!(
                "Standalone mode requested but source has a .git file (linked worktree), \
                 falling back to Linked mode"
            );
            WorktreeType::Linked
        }
    } else {
        requested_type
    };
    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %session_id,
        source = %req.source_worktree_path,
        requested_type = ?requested_type,
        final_creation_mode = ?creation_mode,
        git_dir_is_directory,
        git_ref = req.git_ref.as_deref().unwrap_or("HEAD"),
        "WORKTREE_MODE_RESOLVED: fork worktree creation mode"
    );
    let builder_result = {
        tracing::info!(
            target: WORKTREE_LOG,
            session_id = %session_id,
            worktree_type = ?creation_mode,
            has_cancel_token = cancel_token.is_some(),
            "FORK_BUILDER_START: entering spawn_blocking for WorktreeBuilder::create()"
        );
        let session_id_for_builder = session_id.clone();
        let btrfs_delegate = btrfs_delegate_from_env();
        let grove_enabled = req.grove_worktree.unwrap_or(false);
        let label_for_meta = label_from_path(&worktree_path_str);
        let label_metadata = build_label_metadata(&label_for_meta, false);
        tokio::task::spawn_blocking(move || {
            let mut builder = WorktreeBuilder::new(&source_worktree_path, &dest_path)
                .working_tree_mode(working_tree_mode)
                .ignored_files_mode(IgnoredFilesMode::Skip)
                .creation_mode(to_creation_mode(creation_mode))
                .worktree_kind(fuigo_fast_worktree::WorktreeKind::Fork)
                .session_id(session_id_for_builder)
                .metadata(label_metadata);

            if let Some(ref git_ref) = git_ref {
                builder = builder.git_ref(git_ref);
            }

            if let Some(token) = cancel_token {
                builder = builder.cancellation_token(token);
            }

            if let Some(delegate) = btrfs_delegate {
                builder = builder.btrfs_delegate(delegate);
            }
            if grove_enabled {
                builder = builder.grove_worktree(enabled_grove_opts());
            }

            builder.create()
        })
        .await
    };
    let report = match builder_result {
        Ok(Ok(report)) => {
            tracing::info!(
                target: WORKTREE_LOG,
                session_id = %session_id,
                elapsed_ms = start.elapsed().as_millis() as u64,
                files_copied = report.unignored_copy.files_copied,
                "FORK_BUILDER_DONE: WorktreeBuilder::create() completed successfully"
            );
            report
        }
        Ok(Err(e)) => {
            let was_cancelled = req
                .cancellation_token
                .as_ref()
                .is_some_and(|t| t.is_cancelled());
            tracing::info!(
                target: WORKTREE_LOG,
                session_id = %session_id,
                elapsed_ms = start.elapsed().as_millis() as u64,
                was_cancelled,
                error = %e,
                "FORK_BUILDER_ERR: WorktreeBuilder::create() returned error"
            );
            if was_cancelled {
                cleanup_cancelled_worktree(&worktree_path_str).await;
                return WorktreeStatus::Cancelled { session_id };
            }
            return WorktreeStatus::Error {
                session_id,
                message: format!("Worktree creation failed: {}", e),
            };
        }
        Err(e) => {
            return WorktreeStatus::Error {
                session_id,
                message: format!("Worktree creation task failed: {}", e),
            };
        }
    };

    // Check if the token was tripped after the builder returned Ok
    let was_cancelled = req
        .cancellation_token
        .as_ref()
        .is_some_and(|t| t.is_cancelled());
    if was_cancelled {
        tracing::info!(
            target: WORKTREE_LOG,
            session_id = %session_id,
            elapsed_ms = start.elapsed().as_millis() as u64,
            "FORK_BUILDER_CANCELLED_POST: token tripped after builder returned Ok, cleaning up"
        );
        cleanup_cancelled_worktree(&worktree_path_str).await;
        return WorktreeStatus::Cancelled { session_id };
    }

    let (dirty_modified, dirty_untracked, dirty_deleted) =
        if req.copy_mode == WorktreeCopyMode::Dirty {
            report
                .unignored_copy
                .dirty_files
                .as_ref()
                .map(|d| {
                    (
                        d.modified_files as u32,
                        d.untracked_files as u32,
                        d.deleted_files as u32,
                    )
                })
                .unwrap_or((0, 0, 0))
        } else {
            (0, 0, 0)
        };

    let mut warnings = report.unignored_copy.issues;
    let ignored_files_copied = if let Some(ignored) = report.ignored_copy {
        warnings.extend(ignored.issues);
        ignored.files_copied as u32
    } else {
        0
    };

    let copied_changes = CopiedChangesSummary {
        staged_copied: report.unignored_copy.files_copied as u32,
        modified_copied: dirty_modified,
        untracked_copied: ignored_files_copied + dirty_untracked,
        deletions_applied: dirty_deleted,
        warnings,
    };

    let absolute_path = report.worktree_path.to_string_lossy().to_string();

    let elapsed_ms = start.elapsed().as_millis() as u64;
    tracing::debug!(
        session_id = %req.new_session_id,
        source = %req.source_worktree_path,
        path = %absolute_path,
        commit = %report.commit,
        copy_mode = ?req.copy_mode,
        files_copied = copied_changes.staged_copied,
        elapsed = ?start.elapsed(),
        "forked worktree created"
    );
    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %req.new_session_id,
        source = %req.source_worktree_path,
        path = %absolute_path,
        commit = %report.commit,
        copy_mode = ?req.copy_mode,
        files_copied = copied_changes.staged_copied,
        modified_copied = copied_changes.modified_copied,
        untracked_copied = copied_changes.untracked_copied,
        deletions_applied = copied_changes.deletions_applied,
        elapsed_ms,
        "FORK_OK: forked worktree created successfully"
    );

    WorktreeStatus::Created {
        session_id: req.new_session_id.clone(),
        worktree_path: absolute_path,
        commit: report.commit,
        source_git_root: git_root.map(|p| fuigo_paths::path_key(&p)),
        copied_changes: Some(copied_changes),
    }
}

/// Synchronously create a worktree from another worktree and return the response.
/// Use this when you need the result directly (no notification stream).
pub async fn create_worktree_from_worktree_sync(
    req: &CreateWorktreeFromWorktreeRequest,
) -> Result<CreateWorktreeFromWorktreeResponse> {
    validate_request_operands(req.git_ref.as_deref(), req.label.as_deref())?;
    let source_path: &Path = &fuigo_paths::path_from_key(&req.source_worktree_path);
    let source_git_root = find_git_root_from_path(source_path)
        .ok()
        .map(|p| fuigo_paths::path_key(&p));

    let worktree_path_str =
        resolve_fork_worktree_path(source_path, &req.new_session_id, req.label.as_deref())?;

    if tokio::fs::metadata(&worktree_path_str).await.is_ok() {
        let commit = git_cli(Path::new(&worktree_path_str), &["rev-parse", "HEAD"])
            .await
            .ok();
        return Ok(CreateWorktreeFromWorktreeResponse {
            hook_owned: false,
            status: "exists".to_string(),
            new_session_id: req.new_session_id.clone(),
            worktree_path: worktree_path_str,
            commit,
            copied_changes: None,
            source_git_root,
        });
    }

    let working_tree_mode = match req.copy_mode {
        WorktreeCopyMode::Dirty => WorkingTreeMode::PreserveWorkingTree,
        WorktreeCopyMode::Clean => WorkingTreeMode::CleanAll,
    };

    let source_worktree_path = fuigo_paths::path_from_key(&req.source_worktree_path);
    let dest_path = worktree_path_str.clone();
    let git_ref = req.git_ref.clone();
    let requested_type = req.worktree_type.unwrap_or(WorktreeType::Linked);
    let git_dir_is_directory = fuigo_paths::path_from_key(&req.source_worktree_path)
        .join(".git")
        .is_dir();
    let creation_mode = if requested_type == WorktreeType::Standalone {
        if git_dir_is_directory {
            WorktreeType::Standalone
        } else {
            tracing::warn!(
                target: WORKTREE_LOG,
                session_id = %req.new_session_id,
                source = %req.source_worktree_path,
                requested_type = ?requested_type,
                git_dir_is_directory,
                "WORKTREE_MODE_FALLBACK: standalone requested from linked worktree source; falling back to linked"
            );
            tracing::warn!(
                "Standalone mode requested but source has a .git file (linked worktree), \
                 falling back to Linked mode"
            );
            WorktreeType::Linked
        }
    } else {
        requested_type
    };
    tracing::info!(
        target: WORKTREE_LOG,
        session_id = %req.new_session_id,
        source = %req.source_worktree_path,
        requested_type = ?requested_type,
        final_creation_mode = ?creation_mode,
        git_dir_is_directory,
        git_ref = req.git_ref.as_deref().unwrap_or("HEAD"),
        "WORKTREE_MODE_RESOLVED: sync fork worktree creation mode"
    );
    let session_id_for_builder = req.new_session_id.clone();
    let btrfs_delegate = btrfs_delegate_from_env();
    let grove_enabled = req.grove_worktree.unwrap_or(false);
    let label_for_meta = label_from_path(&worktree_path_str);
    let label_metadata = build_label_metadata(&label_for_meta, false);
    let report = tokio::task::spawn_blocking(move || {
        let mut builder = WorktreeBuilder::new(&source_worktree_path, &dest_path)
            .working_tree_mode(working_tree_mode)
            .ignored_files_mode(IgnoredFilesMode::Skip)
            .creation_mode(to_creation_mode(creation_mode))
            .worktree_kind(fuigo_fast_worktree::WorktreeKind::Fork)
            .session_id(session_id_for_builder)
            .metadata(label_metadata);

        if let Some(ref git_ref) = git_ref {
            builder = builder.git_ref(git_ref);
        }

        if let Some(delegate) = btrfs_delegate {
            builder = builder.btrfs_delegate(delegate);
        }
        if grove_enabled {
            builder = builder.grove_worktree(enabled_grove_opts());
        }

        builder.create()
    })
    .await
    .map_err(|e| anyhow::anyhow!("Worktree creation task failed: {}", e))??;

    let (dirty_modified, dirty_untracked, dirty_deleted) =
        if req.copy_mode == WorktreeCopyMode::Dirty {
            report
                .unignored_copy
                .dirty_files
                .as_ref()
                .map(|d| {
                    (
                        d.modified_files as u32,
                        d.untracked_files as u32,
                        d.deleted_files as u32,
                    )
                })
                .unwrap_or((0, 0, 0))
        } else {
            (0, 0, 0)
        };

    let mut warnings = report.unignored_copy.issues;
    let ignored_files_copied = if let Some(ignored) = report.ignored_copy {
        warnings.extend(ignored.issues);
        ignored.files_copied as u32
    } else {
        0
    };

    let copied_changes = CopiedChangesSummary {
        staged_copied: report.unignored_copy.files_copied as u32,
        modified_copied: dirty_modified,
        untracked_copied: ignored_files_copied + dirty_untracked,
        deletions_applied: dirty_deleted,
        warnings,
    };

    Ok(CreateWorktreeFromWorktreeResponse {
        hook_owned: false,
        status: "created".to_string(),
        new_session_id: req.new_session_id.clone(),
        worktree_path: report.worktree_path.to_string_lossy().to_string(),
        commit: Some(report.commit),
        copied_changes: Some(copied_changes),
        source_git_root,
    })
}

// ============================================================================
// Apply Worktree
// ============================================================================

/// A changed path, what the worktree started from there (`None`: absent), that content when known, and what main's
/// HEAD has there.
type ChangedFile = (GitFileChange, Option<Sig>, Option<Vec<u8>>, Option<Sig>);

#[derive(Debug)]
struct ApplyContext {
    /// The main checkout the worktree applies to.
    main_root: std::path::PathBuf,
    /// The worktree has a [`StartRecord`], so it is known which of main's files it was given.
    recorded: bool,
    changed_files: Vec<ChangedFile>,
    /// Changed paths that cannot be applied because their name is not UTF-8.
    unnamed: Vec<String>,
}

/// The entry at `rel` in `root` and its blob id as git would store it. What sits below a linked folder, or below a
/// file, is not in the checkout, so it is absent. On a blocking thread: hashing reads the whole file.
async fn read_signed(
    root: &PinnedRoot,
    rel: &str,
) -> std::io::Result<(Option<Entry>, Option<Sig>)> {
    let (root, rel) = (root.clone(), rel.to_owned());
    tokio::task::spawn_blocking(move || {
        let entry = match confined_path(&root, &rel, false) {
            Ok(path) => read_entry(&path)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => None,
            Err(e) => return Err(e),
        };
        let sig = entry
            .as_ref()
            .map(|e| blob_sig(root.path(), &rel, e))
            .transpose()
            .map_err(std::io::Error::other)?;
        Ok((entry, sig))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// The signature alone of what [`read_signed`] reads, so a large file is not held in memory.
async fn signature(root: &PinnedRoot, rel: &str) -> std::io::Result<Option<Sig>> {
    let (root, rel) = (root.clone(), rel.to_owned());
    tokio::task::spawn_blocking(move || match confined_path(&root, &rel, false) {
        Ok(_) => sig_at(root.path(), &rel).map_err(std::io::Error::other),
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => Ok(None),
        Err(e) => Err(e),
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Keep what is at `rel` in the main checkout before apply replaces it, unless main's HEAD has it: the exact bytes,
/// in the commit at `reference`, which holds every file this apply saved. libgit2 runs no hook or filter program,
/// signs nothing and needs no configured identity here.
fn save_content(
    root: &PinnedRoot,
    rel: &str,
    sig: Sig,
    reference: &str,
) -> Result<Option<SavedFile>> {
    let repo = Repository::open(root.path())?;
    if tree_sig(&repo.head()?.peel_to_tree()?, rel)? == Some(sig) {
        return Ok(None);
    }
    let path = confined_path(root, rel, false)?;
    let (blob, mode) = if sig.1 {
        let link = read_entry(&path)?.ok_or_else(|| anyhow::anyhow!("the link is gone"))?;
        (repo.blob(&link.bytes)?, git2::FileMode::Link)
    } else {
        let mut file = std::fs::File::open(&path)?;
        let odb = repo.odb()?;
        let len = usize::try_from(file.metadata()?.len())?;
        let mut blob = odb.writer(len, git2::ObjectType::Blob)?;
        std::io::copy(&mut file, &mut blob)?;
        (blob.finalize()?, git2::FileMode::Blob)
    };
    let before = match repo.find_reference(reference) {
        Ok(earlier) => earlier.peel_to_tree()?,
        Err(e) if e.code() == git2::ErrorCode::NotFound => {
            repo.find_tree(repo.treebuilder(None)?.write()?)?
        }
        Err(e) => return Err(e.into()),
    };
    let tree = git2::build::TreeUpdateBuilder::new()
        .upsert(rel, blob, mode)
        .create_updated(&repo, &before)?;
    let by = git2::Signature::now("Fuigo", "fuigo@localhost")?;
    let message = "Uncommitted files replaced by a worktree apply";
    let commit = repo.commit(None, &by, &by, message, &repo.find_tree(tree)?, &[])?;
    repo.reference(reference, commit, true, message)?;
    // By id, so no file name reaches a shell; the ref keeps the blob
    Ok(Some(SavedFile {
        path: rel.to_owned(),
        restore: format!("git cat-file blob {blob}"),
    }))
}

/// The main checkout a worktree applies to: the repository a standalone clone came from, else the main working tree
/// of the linked worktree's repository.
fn apply_target_root(worktree_path: &Path) -> Result<std::path::PathBuf> {
    // A standalone clone is its own common directory, so only its marker names the repository it came from
    let marker = std::fs::read_to_string(worktree_path.join(".git").join(SOURCE_MARKER)).ok();
    let Some(marker) = marker.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return linked_target_root(worktree_path);
    };
    // A command in the clone can rewrite the marker, so the registry decides. The registry is in the Fuigo home: a
    // sandbox that leaves that home writable does not protect it.
    let registered = registered_clone_source(worktree_path)?;
    anyhow::ensure!(
        dunce::canonicalize(marker).is_ok_and(|m| m == registered),
        "{} names {marker} as the checkout it came from, but Fuigo made it from {}; refusing to apply",
        worktree_path.display(),
        registered.display()
    );
    Ok(std::path::PathBuf::from(marker))
}

/// The main working tree of the repository that lists `worktree_path` as its worktree. The worktree's `.git` file only
/// says where to look: a command in the worktree can point it at another repository, but cannot register it there.
fn linked_target_root(worktree_path: &Path) -> Result<std::path::PathBuf> {
    let root = find_main_repo_root_from_path(worktree_path)?;
    let repo = Repository::open(worktree_path)?;
    anyhow::ensure!(
        dunce::canonicalize(&root)? != dunce::canonicalize(worktree_path)?,
        "{} is not a worktree of another checkout, and nothing says which one it came from; refusing to apply it to itself",
        worktree_path.display()
    );
    anyhow::ensure!(
        fuigo_fast_worktree::is_registered_worktree(repo.path(), repo.commondir(), worktree_path),
        "{} is not a registered worktree of {}; refusing to apply (after moving a worktree, run `git worktree repair` in it)",
        worktree_path.display(),
        root.display()
    );
    Ok(root)
}

/// The checkout the registry says the standalone clone `clone` was made from, followed through a clone it was made
/// from in turn (a clone of a clone carries the first clone's marker).
fn registered_clone_source(clone: &Path) -> Result<std::path::PathBuf> {
    let db = open_db()?;
    let mut at = dunce::canonicalize(clone)?;
    for _ in 0..16 {
        let record = db
            .get(&at.to_string_lossy())?
            .ok_or_else(|| anyhow::anyhow!("{} is not a worktree Fuigo made", at.display()))?;
        let source = dunce::canonicalize(&record.source_repo)?;
        if !source.join(".git").join(SOURCE_MARKER).is_file() {
            return Ok(source);
        }
        anyhow::ensure!(
            source != at,
            "the worktree registry no longer says which checkout {} was made from (it was rebuilt); commit the work there and fetch it into the main checkout",
            at.display()
        );
        at = source;
    }
    anyhow::bail!("{}: too many clones of clones", clone.display())
}

/// Blob id and kind of `path` in `tree`, `None` when the tree has no such entry.
fn tree_sig(tree: &git2::Tree<'_>, path: &str) -> Result<Option<Sig>> {
    match tree.get_path(Path::new(path)) {
        Ok(entry) => Ok(Some((
            entry.id(),
            entry.filemode() == i32::from(git2::FileMode::Link),
        ))),
        Err(e) if e.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// For a delta whose name is not UTF-8, which its path as a string only approximates: whether main lacks what the
/// worktree has there. `None` for a UTF-8 name.
fn differs_under_raw_name(
    delta: &git2::DiffDelta<'_>,
    worktree: &str,
    main_root: &Path,
) -> Option<bool> {
    let raw = delta
        .new_file()
        .path()
        .or_else(|| delta.old_file().path())?;
    if raw.to_str().is_some() {
        return None;
    }
    let theirs = read_entry(&Path::new(worktree).join(raw));
    let same = matches!((theirs, read_entry(&main_root.join(raw))), (Ok(a), Ok(b)) if a == b);
    Some(!same)
}

/// Get every file the worktree changed since it forked from the main checkout, with what it started from there.
async fn get_apply_context(worktree_path: &str) -> Result<ApplyContext> {
    let wt_path = worktree_path.to_string();

    tokio::task::spawn_blocking(move || {
        let wt_repo = Repository::open(&wt_path)?;
        let wt_head = get_head_commit(&wt_repo)?;
        // An unreadable record is treated as none: apply then merges, which is the careful side
        let record: Option<StartRecord> = std::fs::read(wt_repo.path().join(START_RECORD))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .filter(|r: &StartRecord| {
                Oid::from_str(&r.head).is_ok_and(|id| wt_repo.find_commit(id).is_ok())
            });

        let main_root = apply_target_root(Path::new(&wt_path))?;
        let main_repo = Repository::open(&main_root)?;
        anyhow::ensure!(
            !main_repo.is_bare(),
            "the main repository at {} is bare: it has no checkout to apply to",
            main_root.display()
        );
        let main_head = get_head_commit(&main_repo)?;
        if main_repo.commondir() != wt_repo.commondir() {
            // A clone has main's history only up to when it was made: borrow main's objects to find the fork point
            let objects = main_repo.commondir().join("objects");
            wt_repo
                .odb()?
                .add_disk_alternate(&objects.to_string_lossy())?;
        }

        let mut changed_files = Vec::new();
        let mut seen_paths = HashSet::new();
        let mut unnamed = Vec::new();
        let head_tree = main_repo.find_commit(Oid::from_str(&main_head)?)?.tree()?;

        // 1. Committed changes: diff from the fork point (not main's current HEAD) to the worktree HEAD, so commits
        // main made since the fork are not undone
        let main_oid = Oid::from_str(&main_head)?;
        let wt_oid = Oid::from_str(&wt_head)?;
        let merge_base = wt_repo.merge_base(main_oid, wt_oid)?;
        // After an amend or rebase in main the merge base is older than the commit the worktree was made at
        let is_ancestor =
            |a: Oid, b: Oid| a == b || wt_repo.graph_descendant_of(b, a).unwrap_or(false);
        let base_oid = match record.as_ref().and_then(|r| Oid::from_str(&r.head).ok()) {
            Some(start) if is_ancestor(merge_base, start) && is_ancestor(start, wt_oid) => start,
            _ => merge_base,
        };
        let base_tree = wt_repo.find_commit(base_oid)?.tree()?;
        let wt_tree = wt_repo.find_commit(wt_oid)?.tree()?;
        let start_of = |path: &str| -> Result<(Option<Sig>, Option<Vec<u8>>)> {
            let start = match record.as_ref().and_then(|r| r.files.get(path)) {
                Some(Some((id, link))) => Some((Oid::from_str(id)?, *link)),
                Some(None) => None,
                None => tree_sig(&base_tree, path)?,
            };
            let content = start
                .and_then(|(id, _)| wt_repo.find_blob(id).ok())
                .map(|blob| blob.content().to_vec());
            Ok((start, content))
        };

        let mut opts = DiffOptions::new();
        let diff = wt_repo.diff_tree_to_tree(Some(&base_tree), Some(&wt_tree), Some(&mut opts))?;

        for (idx, delta) in diff.deltas().enumerate() {
            let Some(path) = delta_path(&delta) else {
                continue;
            };

            if let Some(differs) = differs_under_raw_name(&delta, &wt_path, &main_root) {
                if differs && seen_paths.insert(path.clone()) {
                    unnamed.push(path);
                }
                continue;
            }

            let change_type = change_type_from_git2_delta(delta.status());

            let (additions, deletions) = git2::Patch::from_diff(&diff, idx)
                .ok()
                .flatten()
                .and_then(|p| p.line_stats().ok())
                .map(|(_, a, d)| (a as u64, d as u64))
                .unwrap_or((0, 0));

            seen_paths.insert(path.clone());
            let (start, content) = start_of(&path)?;
            let in_head = tree_sig(&head_tree, &path)?;
            changed_files.push((
                GitFileChange {
                    path,
                    old_path: None,
                    change_type,
                    staged: None,
                    additions,
                    deletions,
                    patch: None,
                    patch_bytes: None,
                    patch_lines: None,
                    old_text: None,
                    new_text: None,
                },
                start,
                content,
                in_head,
            ));
        }

        // 2. Dirty (uncommitted) changes in the worktree. A failure here must fail the apply: those changes would
        // otherwise be left out of a reported success.
        for delta in dirty_diff(&wt_repo, &wt_tree)?.deltas() {
            let Some(path) = delta_path(&delta) else {
                continue;
            };
            if seen_paths.contains(&path) {
                continue;
            }
            if let Some(differs) = differs_under_raw_name(&delta, &wt_path, &main_root) {
                if differs && seen_paths.insert(path.clone()) {
                    unnamed.push(path);
                }
                continue;
            }

            let change_type = change_type_from_git2_delta(delta.status());

            seen_paths.insert(path.clone());
            let (start, content) = start_of(&path)?;
            let in_head = tree_sig(&head_tree, &path)?;
            changed_files.push((
                GitFileChange {
                    path,
                    old_path: None,
                    change_type,
                    staged: None,
                    additions: 0,
                    deletions: 0,
                    patch: None,
                    patch_bytes: None,
                    patch_lines: None,
                    old_text: None,
                    new_text: None,
                },
                start,
                content,
                in_head,
            ));
        }

        Ok(ApplyContext {
            main_root,
            recorded: record.is_some(),
            changed_files,
            unnamed,
        })
    })
    .await?
}

/// The one way apply changes the main checkout: put `content` at `rel` in `root` (`None`: delete it). Nothing is
/// written or deleted through a linked folder ([`confined_path`]); a link at `rel` itself is replaced, never written
/// through; a link from the worktree is made as a link, and only when it leads to a place inside `root`.
fn write_confined(root: &PinnedRoot, rel: &str, content: Option<&Entry>) -> std::io::Result<()> {
    if let Some(entry) = content.filter(|e| e.link)
        && !link_stays_inside(root, &root.path().join(rel), &entry.bytes)
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "the link leads outside the checkout",
        ));
    }
    let dest = confined_path(root, rel, content.is_some())?;
    match content {
        Some(entry) if entry.link => write_link(&dest, &entry.bytes),
        Some(entry) => {
            let link = if dest.is_symlink() {
                read_entry(&dest)?
            } else {
                None
            };
            if link.is_some() {
                std::fs::remove_file(&dest)?;
            }
            // Replaced, not rewritten in place: a reader in the main checkout
            // (an editor, a build, a watcher) sees the whole old file or the
            // whole new one, never a truncated one. `write_through` keeps what
            // the in-place write kept: the mode (executable bit included),
            // owner, ACLs, and the refusal of a read-only file. A new file
            // gets `0o666 & !umask`, as `write` gave it.
            fuigo_config::write_through::replace_file_contents(
                &dest,
                &entry.bytes,
                fuigo_config::write_through::NewFileMode::Default,
            )
            .inspect_err(|_| {
                if let Some(link) = &link {
                    let _ = write_link(&dest, &link.bytes);
                }
            })
        }
        None => match std::fs::remove_file(&dest) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Make `dest` a symlink to `target`, replacing what is there in one rename.
#[cfg(unix)]
fn write_link(dest: &Path, target: &[u8]) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = dest
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?;
    let tmp = dest.with_file_name(format!(".{}.fuigo-link", name.to_string_lossy()));
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), &tmp)?;
    std::fs::rename(&tmp, dest).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(not(unix))]
fn write_link(_dest: &Path, _target: &[u8]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "a symlink is applied only on Unix",
    ))
}

/// The path of `rel` in `root`, when it stays in the checkout: every folder on the way must be a real folder, never a
/// symlink, and none may be a `.git` (git's own rules for a checkout). Missing folders are made when `create`.
/// shortcut: checked, then used by path, so a folder swapped for a link between the two is followed; open each folder
/// with `openat(O_NOFOLLOW)` if apply must hold against a process racing it inside the main checkout.
fn confined_path(
    root: &PinnedRoot,
    rel: &str,
    create: bool,
) -> std::io::Result<std::path::PathBuf> {
    use std::io::{Error, ErrorKind};
    use std::path::Component;
    let rel = Path::new(rel);
    let plain = |c: Component<'_>| matches!(c, Component::Normal(name) if !name.eq_ignore_ascii_case(".git"));
    if !rel.components().all(plain) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "not a path in the checkout",
        ));
    }
    let mut at = root.path().to_path_buf();
    for part in rel.parent().into_iter().flat_map(Path::components) {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(Error::new(
                    ErrorKind::NotADirectory,
                    format!("{} is a symlink or a file, not a folder", at.display()),
                ));
            }
            Err(e) if e.kind() == ErrorKind::NotFound && create => std::fs::create_dir(&at)?,
            // Nothing is below a missing folder: a read finds nothing, a delete has nothing to do
            Err(e) if e.kind() == ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
    }
    Ok(root.path().join(rel))
}

/// Whether a link at `dest`, a path in `root`, pointing at `target` leads to a place inside `root`. Each existing step
/// is resolved as the system would, so a `..` after a linked folder climbs from where that link leads.
fn link_stays_inside(root: &PinnedRoot, dest: &Path, target: &[u8]) -> bool {
    use std::path::Component;
    #[cfg(unix)]
    let target = Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(target));
    #[cfg(not(unix))]
    let target = std::path::PathBuf::from(String::from_utf8_lossy(target).into_owned());
    let mut at = dest.parent().map(Path::to_path_buf).unwrap_or_default();
    for part in target.components() {
        match part {
            Component::ParentDir => {
                at.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                at.push(name);
                if let Ok(real) = dunce::canonicalize(&at) {
                    at = real;
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                at = std::path::PathBuf::from(part.as_os_str())
            }
        }
    }
    at.starts_with(root.path())
}

/// A new file arrives executable when the worktree's is: `x` is added wherever the new file is readable.
#[cfg(unix)]
fn keep_executable(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::metadata(from)?.permissions().mode() & 0o111 == 0 {
        return Ok(());
    }
    let mode = std::fs::metadata(to)?.permissions().mode();
    let executable = std::fs::Permissions::from_mode(mode | ((mode & 0o444) >> 2));
    std::fs::set_permissions(to, executable)
}

pub async fn apply_worktree(req: &ApplyWorktreeRequest) -> Result<ApplyWorktreeResponse> {
    let worktree_path = &req.worktree_path;
    let ctx = get_apply_context(worktree_path).await?;
    let git_root = ctx.main_root;
    let git_root_str = git_root.to_string_lossy().to_string();
    // Without a start record it is unknown which of main's edits the worktree was given, so overwrite merges instead
    let overwrite = req.mode == ApplyMode::Overwrite && ctx.recorded;
    let main = PinnedRoot::pin(&git_root)?;
    let worktree = PinnedRoot::pin(Path::new(worktree_path))?;

    let mut files = Vec::new();
    let mut conflicts = Vec::new();
    let mut failed: Vec<_> = ctx
        .unnamed
        .into_iter()
        .map(|path| ApplyFailure {
            path,
            error: "its name is not UTF-8".to_owned(),
        })
        .collect();
    let mut saved = Vec::new();
    let saved_ref = format!(
        "refs/fuigo/apply-saved/{}-{}",
        chrono::Utc::now().format("%Y%m%d-%H%M%S"),
        uuid::Uuid::new_v4().simple()
    );
    let fail = |path: &str, e: std::io::Error| ApplyFailure {
        path: path.to_owned(),
        error: e.to_string(),
    };

    for (file_change, start, base, in_head) in ctx.changed_files {
        let (theirs, theirs_sig) = match read_signed(&worktree, &file_change.path).await {
            Ok(theirs) => theirs,
            Err(e) => {
                failed.push(fail(&file_change.path, e));
                continue;
            }
        };
        // Still what the worktree started with: it has no change here, so main's version stays
        if theirs_sig == start {
            continue;
        }

        let ours_sig = signature(&main, &file_change.path).await;
        // Overwrite replaces main's version whatever it is; Merge only where main has not touched it since the fork
        // and has nothing uncommitted there
        let untouched = matches!(&ours_sig, Ok(ours) if *ours == start && *ours == in_head);
        if !overwrite && !untouched {
            let ours = match ours_sig {
                // Both made the same change
                Ok(ours_sig) if ours_sig == theirs_sig => continue,
                Ok(_) => read_signed(&main, &file_change.path).await,
                Err(e) => Err(e),
            };
            let ours = match ours {
                Ok((ours, _)) => ours.map(|e| e.bytes),
                Err(e) => {
                    failed.push(fail(&file_change.path, e));
                    continue;
                }
            };
            let theirs = theirs.map(|e| e.bytes);
            let text = |side: &Option<Vec<u8>>| {
                side.as_ref()
                    .and_then(|bytes| String::from_utf8(bytes.clone()).ok())
            };
            let binary = [&base, &ours, &theirs].iter().any(|side| {
                side.as_ref()
                    .is_some_and(|b| std::str::from_utf8(b).is_err())
            });
            conflicts.push(FileConflict {
                path: file_change.path,
                change_type: file_change.change_type,
                base: text(&base),
                ours: text(&ours),
                theirs: text(&theirs),
                binary,
            });
            continue;
        }
        let (from, root, rel) = (worktree.clone(), main.clone(), file_change.path.clone());
        let reference = saved_ref.clone();
        let done = tokio::task::spawn_blocking(move || {
            // The file is gone because the worktree has a file or link where main has its folder. Apply never replaces
            // that folder, so deleting what is in it would only lose it.
            if theirs.is_none()
                && matches!(ours_sig, Ok(Some(_)))
                && let Err(e) = confined_path(&from, &rel, false)
            {
                return (None, Err(e));
            }
            #[cfg(unix)]
            let new = matches!(ours_sig, Ok(None));
            // Saved before anything is written or deleted, so nothing that fails later can lose it
            let kept = match ours_sig {
                Ok(Some(sig)) if Some(sig) != theirs_sig => {
                    save_content(&root, &rel, sig, &reference)
                }
                Ok(_) => Ok(None),
                // Unreadable in main: neither saved nor replaced
                Err(e) => return (None, Err(e)),
            };
            let kept = match kept {
                Ok(kept) => kept,
                Err(e) => {
                    let error =
                        format!("not changed, because its content could not be saved: {e:#}");
                    return (None, Err(std::io::Error::other(error)));
                }
            };
            let written = write_confined(&root, &rel, theirs.as_ref());
            #[cfg(unix)]
            let written = written.and_then(|()| match &theirs {
                Some(entry) if new && !entry.link => {
                    keep_executable(&from.path().join(&rel), &root.path().join(&rel))
                }
                _ => Ok(()),
            });
            (kept, written)
        })
        .await;
        let (kept, written) = done.unwrap_or_else(|e| (None, Err(std::io::Error::other(e))));
        match (written, kept) {
            (Ok(()), kept) => {
                saved.extend(kept);
                files.push(file_change);
            }
            (Err(e), kept) => {
                saved.extend(kept);
                failed.push(fail(&file_change.path, e));
            }
        }
    }

    if !failed.is_empty() {
        Ok(ApplyWorktreeResponse::Failed {
            files,
            conflicts,
            failed,
            saved,
        })
    } else if conflicts.is_empty() {
        Ok(ApplyWorktreeResponse::Success {
            files,
            git_root: git_root_str,
            saved,
        })
    } else {
        Ok(ApplyWorktreeResponse::Conflicts {
            files,
            conflicts,
            saved,
        })
    }
}

// ============================================================================
// Jujutsu workspace isolation
// ============================================================================

use crate::session::git::{jj_cli, jj_cli_mut};

/// Short commit ID of the working-copy commit in a jj workspace.
async fn jj_commit_id(cwd: &Path) -> Option<String> {
    jj_cli(
        cwd,
        &[
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "commit_id.shortest(12)",
        ],
    )
    .await
    .ok()
}

/// Create a jj workspace for subagent isolation.
pub async fn create_jj_workspace(
    req: &CreateWorktreeFromWorktreeRequest,
) -> Result<CreateWorktreeFromWorktreeResponse> {
    validate_request_operands(req.git_ref.as_deref(), req.label.as_deref())?;
    let source_path: &Path = &fuigo_paths::path_from_key(&req.source_worktree_path);
    let source_git_root = find_git_root_from_path(source_path)
        .ok()
        .map(|p| fuigo_paths::path_key(&p));
    let dest = resolve_fork_worktree_path(source_path, &req.new_session_id, req.label.as_deref())?;

    if tokio::fs::metadata(&dest).await.is_ok() {
        let commit = jj_commit_id(Path::new(&dest)).await;
        return Ok(CreateWorktreeFromWorktreeResponse {
            hook_owned: false,
            status: "exists".to_string(),
            new_session_id: req.new_session_id.clone(),
            worktree_path: dest,
            commit,
            copied_changes: None,
            source_git_root,
        });
    }

    let name = req.new_session_id.replace(['/', '\\', '.'], "-");

    // Ensure parent directory exists: jj workspace add doesn't create it.
    if let Some(parent) = Path::new(&dest).parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    tracing::info!(
        source = %req.source_worktree_path,
        dest = %dest,
        name = %name,
        "creating jj workspace"
    );

    jj_cli_mut(
        source_path,
        &["workspace", "add", &dest, "--name", &name, "-r", "@"],
    )
    .await
    .map_err(|e| anyhow::anyhow!("jj workspace add failed: {e}"))?;

    let commit = jj_commit_id(Path::new(&dest)).await;
    tracing::info!(dest = %dest, commit = ?commit, "jj workspace created");

    Ok(CreateWorktreeFromWorktreeResponse {
        hook_owned: false,
        status: "created".to_string(),
        new_session_id: req.new_session_id.clone(),
        worktree_path: dest,
        commit,
        copied_changes: None,
        source_git_root,
    })
}

/// Remove a jj workspace: forget + delete directory.
pub async fn remove_jj_workspace(workspace_path: &str) -> Result<()> {
    let path = Path::new(workspace_path);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .replace(['/', '\\', '.'], "-");

    #[cfg(windows)]
    if path.try_exists()? {
        let root = path.to_owned();
        tokio::task::spawn_blocking(move || fuigo_fast_worktree::check_removal(&root)).await??;
    }

    // Run inside the workspace: with no name `jj workspace forget` forgets the workspace it runs in, whatever it was
    // called when created (the session id, not this folder's name).
    let forgotten = path.is_dir() && jj_cli_mut(path, &["workspace", "forget"]).await.is_ok();
    if !forgotten && let Ok(root) = find_git_root_from_path(path) {
        let _ = jj_cli_mut(&root, &["workspace", "forget", &name]).await;
    }

    if path.exists() {
        tracing::info!(path = %workspace_path, "removing jj workspace directory");
        tokio::fs::remove_dir_all(path).await?;
    }
    Ok(())
}

// ============================================================================
// Resume / Rehydrate types (types only; impl stays in shell)
// ============================================================================

/// Request to resume an existing session in a fresh worktree.
///
/// ACP equivalent of `fuigo -w -r <session_id>` (optionally with `--ref`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeSessionInWorktreeRequest {
    pub session_id: String,
    pub source_cwd: String,
    #[serde(default = "default_copy_mode")]
    pub copy_mode: WorktreeCopyMode,
    /// Falls back to the agent's configured default when absent.
    #[serde(default)]
    pub worktree_type: Option<WorktreeType>,
    /// Whether to restore the session's original working-tree state in the worktree.
    #[serde(default)]
    pub restore_code: Option<bool>,
    /// Branch, tag, or commit to base the worktree on (CLI `--ref` / `--worktree-ref`).
    /// When set, the worktree is a clean checkout of this ref (dirty overlay is ignored).
    #[serde(default)]
    pub git_ref: Option<String>,
    /// `/fork --at N`: keep prompts `0..=target_prompt_index` (0-based, inclusive) in the forked session. `None` copies everything.
    #[serde(default)]
    pub target_prompt_index: Option<usize>,
    /// The request's `_meta` (1.0.36 item a: the launch policy key and hash a governed source requires to fork).
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Map<String, serde_json::Value>>,
}

/// Response from `fuigo/git/worktree/resume_session`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResumeSessionInWorktreeResponse {
    #[serde(default)]
    pub hook_owned: bool,
    /// The *forked* session ID (not the original); load this in the worktree.
    pub session_id: String,
    pub worktree_path: String,
    /// Working directory inside the worktree, preserving any subdirectory offset from `source_cwd`.
    pub effective_cwd: String,
    pub remote_restored: bool,
    pub parent_session_id: String,
    pub chat_messages_copied: usize,
    pub updates_copied: usize,
    /// Whether working-tree state was restored.
    #[serde(default)]
    pub code_restored: bool,
    /// Human-readable summary of what was restored (for display).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_summary: Option<String>,
    /// Restoration depth: `Full` restores HEAD plus staged, unstaged, and untracked; `HeadOnly` checks out HEAD only.
    /// `None` means no restore was attempted.
    /// Serialises as `"full"` / `"head_only"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_degree: Option<crate::session::git::RestoreDegree>,
    /// Per-file problems copying into the new worktree (it was still created, so untracked or
    /// ignored files); shown to the user as one line, listed in the log.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copy_warnings: Vec<String>,
    /// Response `_meta`: the launch policy ack for a governed fork (1.0.36 item a).
    #[serde(default, rename = "_meta", skip_serializing_if = "Option::is_none")]
    pub meta: Option<serde_json::Value>,
}

/// Request to rehydrate a session in a worktree, preserving the original session identity.
/// Designed for host recovery after restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RehydrateSessionRequest {
    /// Original session ID to restore (preserved as-is).
    pub session_id: String,
    /// The CWD the session was using.
    pub source_cwd: String,
    /// Path to the main git repository root.
    pub repo_root: String,
    /// Worktree path to recreate.
    #[serde(default)]
    pub worktree_path: Option<String>,
}

/// Response from `fuigo/session/rehydrate`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RehydrateSessionResponse {
    /// Same session ID as the request (identity preserved).
    pub session_id: String,
    /// Same worktree path as the request (recreated in place).
    pub worktree_path: String,
    /// Same CWD as the request.
    pub effective_cwd: String,
    pub codebase_restored: bool,
    pub session_state_restored: bool,
    pub memory_restored: bool,
    pub warnings: Vec<String>,
}

// ============================================================================
// Worktree Management / DB
// ============================================================================

use fuigo_fast_worktree::{
    DbStats, GcOptions, GcReport, ListFilter, WorktreeAutoGcLayer, WorktreeDb, WorktreeKind,
    WorktreeRecord, gc_worktrees as fw_gc_worktrees, rebuild_worktree_db, resolve_fuigo_home,
    resolve_worktree_auto_gc_from_layers, run_auto_gc_pass,
};

pub fn open_db() -> Result<WorktreeDb> {
    WorktreeDb::open_default()
}

pub fn list_worktrees(
    repo: Option<&str>,
    types: &[String],
    include_all: bool,
) -> Result<Vec<WorktreeRecord>> {
    let db = open_db()?;

    let kind = if types.len() == 1 {
        Some(WorktreeKind::from_str_lossy(&types[0]))
    } else {
        None
    };

    let filter = ListFilter {
        repo_name: repo.map(str::to_owned),
        source_repo: None,
        kind,
        status: None,
        include_dead: include_all,
    };

    let mut records = db.list(&filter)?;

    // Client-side filter when multiple --type values are given.
    if types.len() > 1 {
        records.retain(|r| types.iter().any(|t| t == r.kind.as_str()));
    }

    Ok(records)
}

pub fn show_worktree(id_or_path: &str) -> Result<Option<WorktreeRecord>> {
    let db = open_db()?;
    db.get(id_or_path)
}

pub fn gc_worktrees_mgmt(
    dry_run: bool,
    max_age_secs: Option<i64>,
    force: bool,
) -> Result<GcReport> {
    let db = open_db()?;
    let opts = GcOptions {
        max_age_secs,
        force,
        dry_run,
        ..Default::default()
    };
    fw_gc_worktrees(&db, &opts)
}

fn resolve_mgmt_path(id_or_path: &str) -> Result<std::path::PathBuf> {
    // DB lookup only: resolve_worktree_by_id_or_path canonicalizes and calls exists() on path misses
    // That hangs on a wedged NFS dest before salvage/clean/detach can run
    let db = open_db()?;
    if let Some(rec) = db.get(id_or_path)? {
        return Ok(rec.path);
    }
    Ok(std::path::PathBuf::from(id_or_path))
}

pub fn detach_worktree_mgmt(
    id_or_path: &str,
    allow_copy: bool,
) -> Result<fuigo_fast_worktree::DetachReply> {
    let path = resolve_mgmt_path(id_or_path)?;
    let client = fuigo_fast_worktree::NfsWorktreeClient::from_opts(
        &fuigo_fast_worktree::NfsWorktreeOpts::default(),
    );
    client.detach_worktree(&path, allow_copy)
}

pub fn salvage_worktree_mgmt(
    id_or_path: &str,
    out: &str,
) -> Result<fuigo_fast_worktree::SalvageReply> {
    let path = resolve_mgmt_path(id_or_path)?;
    let client = fuigo_fast_worktree::NfsWorktreeClient::from_opts(
        &fuigo_fast_worktree::NfsWorktreeOpts::default(),
    );
    match client.salvage_worktree(&path, std::path::Path::new(out)) {
        Ok(r) => Ok(r),
        Err(e) if e.to_string().contains("unreachable") => {
            fuigo_fast_worktree::local_salvage(&path, std::path::Path::new(out))
        }
        Err(e) => Err(e),
    }
}

pub fn clean_artifacts_mgmt(id_or_path: &str) -> Result<fuigo_fast_worktree::CleanArtifactsReply> {
    let path = resolve_mgmt_path(id_or_path)?;
    let client = fuigo_fast_worktree::NfsWorktreeClient::from_opts(
        &fuigo_fast_worktree::NfsWorktreeOpts::default(),
    );
    match client.clean_artifacts(&path) {
        Ok(r) => Ok(r),
        Err(e) if e.to_string().contains("unreachable") => {
            fuigo_fast_worktree::local_clean_artifacts(&path)
        }
        Err(e) => Err(e),
    }
}

/// Map settings to a resolve layer (shared by shell and workspace).
pub fn worktree_auto_gc_layer_from_settings(
    s: &fuigo_config_types::WorktreeAutoGcSettings,
) -> WorktreeAutoGcLayer {
    use fuigo_config_types::WorktreeKindMaxAge;
    use std::collections::BTreeMap;

    // Exhaustive destructure: a new settings field becomes a compile error here
    // Otherwise it would be a silently dropped knob on both the shell and workspace resolve paths
    let fuigo_config_types::WorktreeAutoGcSettings {
        enabled,
        max_age_secs,
        min_interval_secs,
        dry_run,
        include_orphan_snapshots,
        max_age_by_kind,
        include_rebuild,
        rebuild_min_interval_secs,
    } = s;

    let max_age_by_kind = max_age_by_kind
        .as_ref()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| {
                    let kind = WorktreeKind::from_str_opt(k)?;
                    let age = match v {
                        WorktreeKindMaxAge::Secs(n) => Some(*n),
                        WorktreeKindMaxAge::Never => None,
                    };
                    Some((kind, age))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();

    WorktreeAutoGcLayer {
        enabled: *enabled,
        max_age_secs: *max_age_secs,
        min_interval_secs: *min_interval_secs,
        dry_run: *dry_run,
        include_orphan_snapshots: *include_orphan_snapshots,
        max_age_by_kind,
        include_rebuild: *include_rebuild,
        rebuild_min_interval_secs: *rebuild_min_interval_secs,
    }
}

/// Parse `[worktree.auto_gc]` out of the workspace's `$FUIGO_HOME/config.toml`.
///
/// Returns `None` when the table is absent or fails to deserialize.
fn worktree_auto_gc_settings_from_toml(
    root: &toml::Value,
) -> Option<fuigo_config_types::WorktreeAutoGcSettings> {
    root.get("worktree")
        .and_then(|w| w.get("auto_gc"))
        // toml::Value only deserializes by value (no &Value Deserializer).
        .and_then(|v| fuigo_config_types::WorktreeAutoGcSettings::deserialize(v.clone()).ok())
}

/// Remote-blind (env and `$FUIGO_HOME/config.toml` only): opts in only when local `[worktree.auto_gc] enabled = true`, else returns `None`.
/// A forced dry-run would stamp the shared throttle and block the shell agent's remote-aware pass over the same DB, so skip instead.
fn resolve_worktree_auto_gc_local() -> Option<fuigo_fast_worktree::ResolvedWorktreeAutoGc> {
    let local = if let Ok(home) = resolve_fuigo_home() {
        let path = home.join("config.toml");
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(root) = text.parse::<toml::Value>()
        {
            worktree_auto_gc_settings_from_toml(&root)
        } else {
            None
        }
    } else {
        None
    };
    local_auto_gc_policy(local.as_ref())
}

/// Pure opt-in decision (no IO): `None` unless local config explicitly enables the pass.
/// Split out of `resolve_worktree_auto_gc_local` so the fail-safe is testable without touching `$FUIGO_HOME`.
fn local_auto_gc_policy(
    local: Option<&fuigo_config_types::WorktreeAutoGcSettings>,
) -> Option<fuigo_fast_worktree::ResolvedWorktreeAutoGc> {
    // Without an explicit local opt-in, the remote-aware shell pass owns GC
    if !local.and_then(|s| s.enabled).unwrap_or(false) {
        return None;
    }
    let layer = local.map(worktree_auto_gc_layer_from_settings);
    Some(resolve_worktree_auto_gc_from_layers(layer.as_ref(), None))
}

/// Sync auto-GC for handle startup (caller must `spawn_blocking`).
pub fn run_auto_gc_best_effort() {
    let Some(policy) = resolve_worktree_auto_gc_local() else {
        tracing::debug!("auto worktree gc skipped at workspace startup: no local opt-in");
        return;
    };
    run_auto_gc_pass(&policy, "workspace startup");
}

pub fn worktree_db_stats() -> Result<DbStats> {
    let db = open_db()?;
    db.stats()
}

pub fn worktree_db_rebuild() -> Result<fuigo_fast_worktree::RebuildReport> {
    let home = resolve_fuigo_home()?;
    let db = WorktreeDb::open(&home)?;
    rebuild_worktree_db(&db, &home)
}

pub fn worktree_db_path() -> Result<std::path::PathBuf> {
    let home = resolve_fuigo_home()?;
    Ok(WorktreeDb::resolve_db_path(&home))
}

/// Resolve an ID-or-path string to a worktree path via DB lookup, falling back to treating it as a filesystem path.
pub fn resolve_worktree_by_id_or_path(id_or_path: &str) -> Result<Option<std::path::PathBuf>> {
    let db = open_db()?;
    if let Some(rec) = db.get(id_or_path)? {
        return Ok(Some(rec.path));
    }
    let p = std::path::PathBuf::from(id_or_path);
    if p.exists() { Ok(Some(p)) } else { Ok(None) }
}

// ============================================================================
// Repo-wide candidate enumeration (for worktree resume)
// ============================================================================

/// Build a deduplicated, deterministically-ordered list of candidate cwds for the same repository as `current_cwd`.
///
/// Order: exact cwd first, then main repo root (if different), then all tracked worktree paths for the same source repo, sorted alphabetically.
pub fn candidate_worktree_cwds_for_same_repo(current_cwd: &std::path::Path) -> Result<Vec<String>> {
    let main_root = find_main_repo_root_from_path(current_cwd)?;
    let db_records = match open_db() {
        Ok(db) => {
            let filter = fuigo_fast_worktree::ListFilter {
                source_repo: Some(main_root.clone()),
                include_dead: true,
                ..Default::default()
            };
            db.list(&filter).unwrap_or_default()
        }
        Err(_) => Vec::new(),
    };
    // The folder scan is keyed by repository NAME, so two repositories with one name share a folder: keep this repository's
    let fs_paths: Vec<String> = scan_worktree_dirs_on_disk(&main_root)
        .into_iter()
        .filter(|path| worktree_belongs_to_repo(Path::new(path), &main_root))
        .collect();
    let mut candidates = build_candidate_list(
        &fuigo_paths::path_key(current_cwd),
        &fuigo_paths::path_key(&main_root),
        &db_records,
        &fs_paths,
    );
    // From a folder inside the repository, the same folder in each worktree is where sessions started there live
    let roots: Vec<String> = candidates.iter().skip(1).cloned().collect();
    let same_folder = same_subfolder_candidates(
        &fuigo_paths::path_key(current_cwd),
        &fuigo_paths::path_key(&main_root),
        &roots,
    );
    for (offset, path) in same_folder.into_iter().enumerate() {
        if !candidates.contains(&path) {
            candidates.insert(1 + offset, path);
        }
    }
    // A submodule is a repository of its own, so its worktrees are none of the superproject's. The superproject's
    // worktrees each hold the same submodule at the same path: the sessions started there belong with these
    if let Some((super_root, within)) = superproject_of(&main_root) {
        let inside = current_cwd
            .strip_prefix(&main_root)
            .unwrap_or(Path::new(""));
        if let Ok(super_candidates) = candidate_worktree_cwds_for_same_repo(&super_root) {
            for root in super_candidates {
                let path = fuigo_paths::path_key(
                    &fuigo_paths::path_from_key(&root).join(&within).join(inside),
                );
                if !candidates.contains(&path) {
                    candidates.push(path);
                }
            }
        }
    }
    Ok(candidates)
}

/// The repository that holds `repo_root` as a submodule, and the submodule's path inside it; `None` for a repository
/// that is not a registered submodule of the repository around it.
fn superproject_of(repo_root: &Path) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    let parent = repo_root.parent()?;
    let outer = Repository::discover(parent).ok()?;
    let outer_root = crate::session::git::repo_workdir(&outer, parent)?;
    let within = repo_root.strip_prefix(&outer_root).ok()?.to_path_buf();
    outer.find_submodule(within.to_str()?).ok()?;
    Some((outer_root, within))
}

/// The folder `current_cwd` names, relative to whichever of `main_root` or `worktree_roots` contains it, joined onto every
/// OTHER root: the same subfolder in the main checkout and in each worktree. Empty when `current_cwd` is a root itself or
/// is inside none of them.
pub fn same_subfolder_candidates(
    current_cwd: &str,
    main_root: &str,
    worktree_roots: &[String],
) -> Vec<String> {
    let all: Vec<&str> = std::iter::once(main_root)
        .chain(worktree_roots.iter().map(String::as_str))
        .collect();
    let cwd: &Path = &fuigo_paths::path_from_key(current_cwd);
    // The deepest root that contains the cwd is the checkout it is in
    let Some((home_root, relative)) = all
        .iter()
        .filter_map(|root| {
            cwd.strip_prefix(fuigo_paths::path_from_key(root))
                .ok()
                .map(|rel| (*root, rel))
        })
        .min_by_key(|(_, rel)| rel.components().count())
    else {
        return Vec::new();
    };
    if relative.as_os_str().is_empty() {
        return Vec::new();
    }
    all.iter()
        .filter(|root| **root != home_root)
        .map(|root| fuigo_paths::path_key(&fuigo_paths::path_from_key(root).join(relative)))
        .collect()
}

/// Whether `worktree` (a folder found under the shared worktree directory) is a checkout of the repository at `main_root`:
/// a linked worktree whose git directory is that repository's, or a standalone clone that records it as its source.
fn worktree_belongs_to_repo(worktree: &Path, main_root: &Path) -> bool {
    let canon = |p: &Path| dunce::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if let Ok(marker) = std::fs::read_to_string(worktree.join(".git").join("fuigo-worktree-source"))
    {
        let source = marker.trim();
        if !source.is_empty() {
            return canon(Path::new(source)) == canon(main_root);
        }
    }
    let common = |path: &Path| {
        git2::Repository::open(path)
            .ok()
            .map(|r| canon(r.commondir()))
    };
    match (common(worktree), common(main_root)) {
        (Some(theirs), Some(ours)) => theirs == ours,
        // Cannot tell: keep it, as before
        _ => true,
    }
}

/// Scan `~/.fuigo/worktrees/<repo_name>/` for subdirectories not tracked
/// in the DB. Returns a sorted list of absolute directory paths.
fn scan_worktree_dirs_on_disk(main_repo_root: &std::path::Path) -> Vec<String> {
    let base = worktree_base_dir(main_repo_root);
    let entries = match std::fs::read_dir(&base) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut paths: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter(|e| e.path().join(".git").exists())
        .filter_map(|e| {
            dunce::canonicalize(e.path())
                .ok()
                .and_then(|p| p.to_str().map(String::from))
        })
        .collect();
    paths.sort();
    paths
}

/// Pure logic for candidate list construction.
/// Separated for deterministic testing without git repos or a real worktree DB.
///
/// `fs_paths` contains directories discovered via filesystem scan of the worktree base dir.
/// These act as a fallback for worktrees not tracked in the DB (e.g. created before the DB existed or after DB corruption).
pub fn build_candidate_list(
    current_cwd: &str,
    main_repo_root: &str,
    db_records: &[fuigo_fast_worktree::WorktreeRecord],
    fs_paths: &[String],
) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut candidates = Vec::new();

    let mut add = |path: &str| {
        if !path.is_empty() && seen.insert(path.to_owned()) {
            candidates.push(path.to_owned());
        }
    };

    add(current_cwd);
    add(main_repo_root);

    let mut wt_paths: Vec<&str> = db_records
        .iter()
        .map(|r| r.path.to_str().unwrap_or_default())
        .collect();
    wt_paths.sort();
    for p in wt_paths {
        add(p);
    }

    for p in fs_paths {
        add(p);
    }
    candidates
}

#[cfg(test)]
mod tests {
    // ---- P49: write_confined replaces atomically ----

    /// [`write_confined`] at `dest`, with its nearest existing folder as the checkout.
    async fn apply_file_content(dest: &Path, content: Option<&Entry>) -> std::io::Result<()> {
        let root = dest.ancestors().skip(1).find(|p| p.is_dir()).unwrap();
        let rel = dest.strip_prefix(root).unwrap().to_str().unwrap();
        write_confined(&PinnedRoot::pin(root)?, rel, content)
    }

    #[test]
    fn a_path_through_a_git_folder_or_out_of_the_checkout_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = PinnedRoot::pin(dir.path()).unwrap();
        for rel in [
            ".git/hooks/post-checkout",
            "sub/.GIT/config",
            "../out.txt",
            "/out.txt",
        ] {
            let err = write_confined(&root, rel, Some(&file(b"x"))).expect_err(rel);
            assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{rel}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    fn file(bytes: &[u8]) -> Entry {
        Entry {
            bytes: bytes.to_vec(),
            link: false,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn applied_content_replaces_the_file_and_keeps_its_mode() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("run.sh");
        std::fs::write(&dest, "old\n").unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o751)).unwrap();
        let ino = std::fs::metadata(&dest).unwrap().ino();
        assert!(
            apply_file_content(&dest, Some(&file(b"new\n")))
                .await
                .is_ok()
        );
        let md = std::fs::metadata(&dest).unwrap();
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new\n");
        assert_eq!(md.permissions().mode() & 0o7777, 0o751, "mode kept");
        assert_ne!(md.ino(), ino, "replaced, not rewritten in place");
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["run.sh"], "no temp left behind");
    }

    /// A symlink in main is replaced by the file, never written through: its target may be anywhere.
    #[cfg(unix)]
    #[tokio::test]
    async fn applied_content_replaces_a_symlink_instead_of_writing_through_it() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        let link = dir.path().join("link.txt");
        std::fs::write(&real, "old").unwrap();
        std::os::unix::fs::symlink("real.txt", &link).unwrap();
        assert!(apply_file_content(&link, Some(&file(b"new"))).await.is_ok());
        assert!(std::fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "old");
    }

    /// A dangling symlink in main is replaced by the file; nothing is created where it pointed.
    #[cfg(unix)]
    #[tokio::test]
    async fn applied_content_replaces_a_dangling_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink("missing.txt", &link).unwrap();
        assert!(apply_file_content(&link, Some(&file(b"new"))).await.is_ok());
        assert!(std::fs::symlink_metadata(&link).unwrap().is_file());
        assert_eq!(std::fs::read_to_string(&link).unwrap(), "new");
        assert!(!dir.path().join("missing.txt").exists());
    }

    /// Replacing an existing file stages it owner-only (`0600`) while it fills,
    /// whatever the umask; the real mode is applied after the write. A new file
    /// gets exactly what `std::fs::write` would have given it.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_temp_is_owner_only_and_a_new_file_gets_the_default_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("secret.txt");
        std::fs::write(&dest, "old").unwrap();
        std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(apply_file_content(&dest, Some(&file(b"new"))).await.is_ok());
        let temps = fuigo_config::write_through::fault::temps_under(dir.path());
        assert_eq!(temps.len(), 1, "{temps:?}");
        assert_eq!(
            temps[0].1,
            Some(0o600),
            "temp must be owner-only while it fills"
        );
        assert_eq!(
            std::fs::metadata(&dest).unwrap().permissions().mode() & 0o7777,
            0o640
        );

        let control = dir.path().join("control.txt");
        std::fs::write(&control, "x").unwrap();
        let fresh = dir.path().join("fresh.txt");
        assert!(apply_file_content(&fresh, Some(&file(b"x"))).await.is_ok());
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o7777,
            std::fs::metadata(&control).unwrap().permissions().mode() & 0o7777,
            "a new file gets what std::fs::write gives it"
        );
    }

    /// When the owner/group cannot be carried over (a non-root process
    /// rewriting someone else's file; simulated), the replacement is refused
    /// and the file left exactly as it was: no wrong-group publication, and no
    /// non-atomic in-place rewrite either.
    #[cfg(unix)]
    #[test]
    fn an_owner_that_cannot_be_kept_refuses_the_replacement() {
        use fuigo_config::write_through::{NewFileMode, fault, replace_file_contents};
        use std::os::unix::fs::MetadataExt as _;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("theirs.txt");
        std::fs::write(&dest, "old old old").unwrap();
        let ino = std::fs::metadata(&dest).unwrap().ino();
        fault::CHOWN_FAILS.with(|c| c.set(true));
        let result = replace_file_contents(&dest, b"new", NewFileMode::Default);
        fault::CHOWN_FAILS.with(|c| c.set(false));
        let err = result.expect_err("must refuse");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old old old");
        assert_eq!(std::fs::metadata(&dest).unwrap().ino(), ino, "untouched");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "temp removed: {names:?}");
    }

    /// A file whose name is near the 255-byte limit is applied too (its temp
    /// name is bounded).
    #[tokio::test]
    async fn a_long_file_name_is_applied() {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("{}.txt", "a".repeat(246));
        let dest = dir.path().join(&name);
        std::fs::write(&dest, "old").unwrap();
        assert!(apply_file_content(&dest, Some(&file(b"new"))).await.is_ok());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
    }

    #[tokio::test]
    async fn applied_content_creates_a_new_file_and_none_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a/b/new.txt");
        assert!(apply_file_content(&dest, Some(&file(b"x"))).await.is_ok());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "x");
        assert!(apply_file_content(&dest, None).await.is_ok());
        assert!(!dest.exists());
    }

    /// A reader polling the file while it is applied never sees a partial file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_concurrent_reader_never_sees_a_partial_applied_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("big.txt");
        let a = "a".repeat(512 * 1024);
        let b = "b".repeat(512 * 1024);
        std::fs::write(&dest, &a).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (dest, stop) = (dest.clone(), stop.clone());
            let (a, b) = (a.clone(), b.clone());
            std::thread::spawn(move || {
                let mut reads = 0usize;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) || reads < 50 {
                    let got = std::fs::read_to_string(&dest).unwrap();
                    assert!(got == a || got == b, "partial file of {} bytes", got.len());
                    reads += 1;
                }
                reads
            })
        };
        for i in 0..60 {
            let next = if i % 2 == 0 { &b } else { &a };
            assert!(
                apply_file_content(&dest, Some(&file(next.as_bytes())))
                    .await
                    .is_ok()
            );
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(reader.join().unwrap() >= 50);
    }

    use super::*;
    use std::time::Duration;

    /// The pager's factory closure feeds these defaults into the snapshot helper, which stores them verbatim.
    /// That guards the helper RPC timeout defaults without referencing the delegate crate.
    #[test]
    fn default_status_config_timeouts_match_legacy_hardcoded_values() {
        let cfg = crate::StatusConfig::default();
        assert_eq!(cfg.agent_rpc_timeout, Duration::from_secs(30));
        assert_eq!(cfg.agent_connect_timeout, Duration::from_secs(5));
    }

    /// The workspace hook is remote-blind, so it runs only on an explicit local opt-in.
    /// Without one it must return `None` (skip), not a forced dry-run pass.
    /// A dry-run would stamp the shared throttle and block the shell agent's real deleting pass.
    #[test]
    fn local_auto_gc_policy_opts_in_only_when_enabled() {
        use fuigo_config_types::WorktreeAutoGcSettings;

        assert!(local_auto_gc_policy(None).is_none(), "no config ⇒ skip");
        assert!(
            local_auto_gc_policy(Some(&WorktreeAutoGcSettings::default())).is_none(),
            "enabled unset ⇒ skip"
        );
        assert!(
            local_auto_gc_policy(Some(&WorktreeAutoGcSettings {
                enabled: Some(false),
                ..Default::default()
            }))
            .is_none(),
            "enabled=false ⇒ skip"
        );
        let policy = local_auto_gc_policy(Some(&WorktreeAutoGcSettings {
            enabled: Some(true),
            ..Default::default()
        }))
        .expect("enabled=true ⇒ run");
        assert!(
            !policy.dry_run,
            "an explicit local opt-in runs a real pass, not a forced dry-run"
        );
    }

    fn git_out(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Create a source repo (one committed file) plus a worktree of it.
    fn repo_with_worktree(temp: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::write(repo.join("tracked.txt"), "original").unwrap();
        git_commit_all(&repo, "initial");

        let wt = temp.path().join("wt");
        WorktreeBuilder::new(&repo, &wt).create().unwrap();
        (repo, wt)
    }

    /// Happy path: the snapshot ref resolves and the worktree dir is removed.
    #[tokio::test]
    async fn snapshot_and_remove_captures_then_deletes() {
        fuigo_test_utils::require_git!();
        let temp = tempfile::TempDir::new().unwrap();
        let (repo, wt) = repo_with_worktree(&temp);

        // Dirty the worktree so the snapshot has real working state to capture.
        std::fs::write(wt.join("tracked.txt"), "edited").unwrap();
        std::fs::write(wt.join("untracked.txt"), "brand new").unwrap();

        let ref_name = "refs/fuigo/subagents/dispose-1";
        let returned = snapshot_and_remove_subagent_worktree(&wt, &repo, ref_name)
            .await
            .unwrap();

        // Returns the ref name to persist, the ref resolves from the main repo, and the worktree directory is gone
        assert_eq!(returned, ref_name);
        assert!(!git_out(&repo, &["rev-parse", ref_name]).is_empty());
        assert!(
            !wt.exists(),
            "worktree dir should be removed after snapshot"
        );
    }

    /// Full cycle (LINKED worktree): snapshot and remove, then rehydrate restores content byte-for-byte.
    #[tokio::test]
    async fn snapshot_and_remove_then_rehydrate_round_trips() {
        fuigo_test_utils::require_git!();
        let temp = tempfile::TempDir::new().unwrap();
        let (repo, wt) = repo_with_worktree(&temp);

        std::fs::write(wt.join("tracked.txt"), "edited").unwrap();
        std::fs::write(wt.join("untracked.txt"), "brand new").unwrap();

        let ref_name = "refs/fuigo/subagents/dispose-2";
        snapshot_and_remove_subagent_worktree(&wt, &repo, ref_name)
            .await
            .unwrap();
        assert!(!wt.exists());

        // Rehydrating from the same ref recreates the exact working state
        let restored = rehydrate_subagent_worktree(&wt, &repo, ref_name, Some("dispose-2"))
            .await
            .unwrap();
        assert_eq!(restored, wt);
        assert_eq!(
            std::fs::read(wt.join("tracked.txt")).unwrap(),
            b"edited",
            "tracked edit must survive the snapshot/rehydrate round trip"
        );
        assert_eq!(
            std::fs::read(wt.join("untracked.txt")).unwrap(),
            b"brand new",
            "untracked file must survive the snapshot/rehydrate round trip"
        );
    }

    /// Full cycle (STANDALONE worktree, the production default).
    /// The snapshot lives in the worktree's OWN `.git`, so it would be destroyed on removal unless transferred into the source repo.
    /// The test FAILS without `transfer_snapshot_to_repo`.
    #[tokio::test]
    async fn snapshot_standalone_worktree_durable_after_removal_round_trips() {
        fuigo_test_utils::require_git!();
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::write(repo.join("tracked.txt"), "original").unwrap();
        git_commit_all(&repo, "initial");

        // Standalone: independent `.git` (own object store and refs)
        let wt = temp.path().join("subagent-standalone");
        WorktreeBuilder::new(&repo, &wt)
            .standalone(true)
            .create()
            .unwrap();
        std::fs::write(wt.join("tracked.txt"), "edited").unwrap();
        std::fs::write(wt.join("untracked.txt"), "brand new").unwrap();

        let ref_name = "refs/fuigo/subagents/standalone-1";
        let returned = snapshot_subagent_worktree(&wt, &repo, ref_name)
            .await
            .unwrap();
        assert_eq!(returned, ref_name);

        // The ref must be durable in the SOURCE repo even though the snapshot was created in the standalone's own `.git`
        assert!(
            !git_out(&repo, &["rev-parse", &format!("{ref_name}^{{commit}}")]).is_empty(),
            "snapshot ref must resolve in the source repo after transfer"
        );

        remove_subagent_worktree(&wt).await.unwrap();
        assert!(!wt.exists());
        // Ref still resolves after the standalone `.git` is gone
        assert!(!git_out(&repo, &["rev-parse", ref_name]).is_empty());

        // Rehydrate resolves the ref against the source repo
        let restored = rehydrate_subagent_worktree(&wt, &repo, ref_name, Some("standalone-1"))
            .await
            .unwrap();
        assert_eq!(restored, wt);
        assert_eq!(
            std::fs::read(wt.join("tracked.txt")).unwrap(),
            b"edited",
            "tracked edit must survive standalone snapshot/rehydrate"
        );
        assert_eq!(
            std::fs::read(wt.join("untracked.txt")).unwrap(),
            b"brand new",
            "untracked file must survive standalone snapshot/rehydrate"
        );
    }

    /// Invariant: a failed snapshot must NOT remove the worktree directory.
    #[tokio::test]
    async fn snapshot_failure_preserves_worktree() {
        fuigo_test_utils::require_git!();
        let temp = tempfile::TempDir::new().unwrap();

        // A plain directory (no git HEAD) makes `snapshot_worktree_to_ref` fail, so removal must never run
        let not_a_worktree = temp.path().join("plain");
        std::fs::create_dir(&not_a_worktree).unwrap();
        std::fs::write(not_a_worktree.join("keep.txt"), "precious").unwrap();

        let result = snapshot_and_remove_subagent_worktree(
            &not_a_worktree,
            &not_a_worktree,
            "refs/fuigo/subagents/dispose-3",
        )
        .await;

        assert!(result.is_err(), "snapshot of a non-worktree must fail");
        assert!(
            not_a_worktree.join("keep.txt").exists(),
            "directory must be preserved when the snapshot fails"
        );
    }

    // Crate-shared env lock and env guards bundled as ONE value
    // Struct field order (see lib.rs) restores the env before the lock releases, regardless of how the caller binds the fixture's return
    use crate::LockedTestEnv;

    /// Point `FUIGO_HOME` at an isolated tempdir (`resolve_fuigo_home` re-reads the env per call by design).
    /// Register one worktree record at `<home>/worktrees/repo/wt` with no `last_accessed_at`.
    ///
    /// Returns `(env, home, worktree dir)`.
    /// The [`LockedTestEnv`] holds the lock and restores `FUIGO_HOME` on drop (before releasing the lock), so the caller may bind it any way.
    fn worktree_db_fixture(
        temp: &tempfile::TempDir,
    ) -> (LockedTestEnv, std::path::PathBuf, std::path::PathBuf) {
        // Canonicalize so the stored record path and `db.get`'s canonicalized query path agree on macOS, where /var resolves to /private/var
        let root = dunce::canonicalize(temp.path()).unwrap();
        let home = root.join("fuigo-home");
        let wt = home.join("worktrees").join("repo").join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        // Acquire the lock, then set the env under it (LockedTestEnv restores the env before releasing the lock on drop)
        let env = LockedTestEnv::lock().set("FUIGO_HOME", &home);

        let db = WorktreeDb::open(&home).unwrap();
        let record = WorktreeRecord {
            id: "wt".to_string(),
            path: wt.clone(),
            source_repo: "/repo".into(),
            repo_name: "repo".to_string(),
            kind: WorktreeKind::Session,
            creation_mode: "linked".to_string(),
            git_ref: None,
            head_commit: None,
            session_id: None,
            creator_pid: None,
            created_at: 100,
            last_accessed_at: None,
            status: fuigo_fast_worktree::WorktreeStatus::Alive,
            metadata: Some(build_label_metadata("my-label", true)),
        };
        db.register(&record).unwrap();
        (env, home, wt)
    }

    #[test]
    fn touch_worktree_for_cwd_sets_last_accessed_for_nested_cwd() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let temp = tempfile::TempDir::new().unwrap();
        let (_env, home, wt) = worktree_db_fixture(&temp);

        let nested = wt.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        touch_worktree_for_cwd(&nested.to_string_lossy());

        let rec = WorktreeDb::open(&home)
            .unwrap()
            .get_by_id("wt")
            .unwrap()
            .unwrap();
        assert!(
            rec.last_accessed_at.is_some(),
            "ancestor walk must resolve the record and write last_accessed_at"
        );
    }

    #[test]
    fn touch_worktree_for_cwd_ignores_non_worktree_paths() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let temp = tempfile::TempDir::new().unwrap();
        let (_env, home, _wt) = worktree_db_fixture(&temp);

        // Outside <home>/worktrees entirely.
        touch_worktree_for_cwd("/definitely/not/a/worktree");
        // The worktrees dir itself is excluded by the walk.
        touch_worktree_for_cwd(&home.join("worktrees").to_string_lossy());

        let rec = WorktreeDb::open(&home)
            .unwrap()
            .get_by_id("wt")
            .unwrap()
            .unwrap();
        assert!(
            rec.last_accessed_at.is_none(),
            "non-worktree cwds must not touch any record"
        );
    }

    #[test]
    fn lookup_worktree_label_resolves_from_nested_cwd() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let temp = tempfile::TempDir::new().unwrap();
        let (_env, _home, wt) = worktree_db_fixture(&temp);

        let nested = wt.join("src");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            lookup_worktree_label(&nested.to_string_lossy()).as_deref(),
            Some("my-label")
        );
        assert_eq!(lookup_worktree_label("/elsewhere"), None);
    }

    /// A cancelled fork's cleanup must remove the partial worktree directory AND deregister it from the source repo's `.git/worktrees/`.
    /// `delegate` is `None` here, exercising the direct removal path.
    #[tokio::test]
    async fn cleanup_cancelled_worktree_removes_dir_and_deregisters() {
        fuigo_test_utils::require_git!();
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};

        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::write(repo.join("tracked.txt"), "original").unwrap();
        git_commit_all(&repo, "initial");

        // A unique basename gives a unique DB id, so a concurrent open_default writer can't clobber this row
        // (FuigoHomeFixture is not visible across crates.)
        let wt = temp.path().join("fork-cancel-wt");
        WorktreeBuilder::new(&repo, &wt).create().unwrap();

        // Capture the `.git/worktrees/<name>` registration the cleanup must drop.
        let git_ptr = std::fs::read_to_string(wt.join(".git")).unwrap();
        let gitdir = git_ptr
            .trim()
            .strip_prefix("gitdir: ")
            .expect("linked worktree has a gitdir pointer");
        let reg_dir = {
            let p = Path::new(gitdir);
            if p.is_relative() {
                wt.join(p)
            } else {
                p.to_path_buf()
            }
        };
        assert!(reg_dir.exists(), "precondition: registration exists");

        cleanup_cancelled_worktree(&wt.to_string_lossy()).await;

        assert!(!wt.exists(), "cancelled worktree dir must be removed");
        assert!(
            !reg_dir.exists(),
            "`.git/worktrees/<name>` registration must be deregistered"
        );
    }

    /// `prepare_worktree_creation` must not leave the in-progress marker set when no async creation follows.
    /// In proxy mode the shell never spawns the async task, so a marker set in prepare would never clear and would wedge every retry in `Creating`.
    #[tokio::test]
    async fn prepare_does_not_strand_in_progress_marker() {
        fuigo_test_utils::require_git!();
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};

        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::write(repo.join("tracked.txt"), "x").unwrap();
        git_commit_all(&repo, "initial");

        // Unique session id so this test's marker can't collide with others sharing the process under `cargo test`
        let session_id = format!("no-strand-{}", std::process::id());
        // dest does not exist yet, so prepare reaches the spawn_task=true branch
        let dest = temp.path().join("new-wt");
        let req = CreateWorktreeRequest {
            session_id: session_id.clone(),
            source_path: repo.to_string_lossy().into_owned(),
            worktree_path: Some(dest.to_string_lossy().into_owned()),
            copy_mode: WorktreeCopyMode::Dirty,
            git_ref: None,
            copy_ignored_in_background: false,
            ignored_skip_patterns: vec![],
            worktree_type: None,
            label: None,
            grove_worktree: None,
        };

        let result = prepare_worktree_creation(&req).await;
        assert!(result.spawn_task, "fresh creation must request a spawn");
        assert!(
            matches!(result.response, Ok(CreateWorktreeResponse::Creating { .. })),
            "must report Creating"
        );
        assert!(
            !is_worktree_in_progress(&session_id).await,
            "prepare must not strand the in-progress marker (proxy wedge)"
        );
    }

    /// Records whether the in-progress marker was set at each status notification, so the test can inspect what the notifier observed mid-creation.
    #[derive(Clone)]
    struct MarkerProbeNotifier {
        session_id: String,
        seen_in_progress: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
    }

    #[async_trait::async_trait]
    impl WorktreeNotificationSender for MarkerProbeNotifier {
        async fn send_worktree_status(&self, _progress: WorktreeStatus) {
            let in_progress = is_worktree_in_progress(&self.session_id).await;
            self.seen_in_progress.lock().unwrap().push(in_progress);
        }
    }

    /// `create_worktree_async` must set the in-progress marker before streaming (so a concurrent prepare dedups) and clear it after.
    /// The probe observes it mid-creation.
    #[tokio::test]
    async fn create_worktree_async_holds_marker_during_creation_and_clears_after() {
        fuigo_test_utils::require_git!();
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};

        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::write(repo.join("tracked.txt"), "x").unwrap();
        git_commit_all(&repo, "initial");

        let session_id = format!("async-marker-{}", std::process::id());
        let dest = temp.path().join("async-wt");
        let req = CreateWorktreeRequest {
            session_id: session_id.clone(),
            source_path: repo.to_string_lossy().into_owned(),
            worktree_path: Some(dest.to_string_lossy().into_owned()),
            copy_mode: WorktreeCopyMode::Dirty,
            git_ref: None,
            copy_ignored_in_background: false,
            ignored_skip_patterns: vec![],
            worktree_type: None,
            label: None,
            grove_worktree: None,
        };

        let notifier = MarkerProbeNotifier {
            session_id: session_id.clone(),
            seen_in_progress: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
        };

        assert!(
            !is_worktree_in_progress(&session_id).await,
            "precondition: not in progress before creation"
        );

        create_worktree_async(req, notifier.clone(), BackgroundCopyContext::new()).await;

        let observed = notifier.seen_in_progress.lock().unwrap().clone();
        assert!(
            observed.iter().any(|&in_progress| in_progress),
            "marker must be set during creation; observed: {observed:?}"
        );
        assert!(
            !is_worktree_in_progress(&session_id).await,
            "marker must be cleared after create_worktree_async completes"
        );
        assert!(dest.exists(), "worktree should have been created");
    }

    /// Fork-flow mirror of `prepare_does_not_strand_in_progress_marker`.
    /// `prepare_worktree_from_worktree` must not strand the marker in the proxy case.
    #[tokio::test]
    async fn fork_prepare_does_not_strand_in_progress_marker() {
        fuigo_test_utils::require_git!();
        let temp = tempfile::TempDir::new().unwrap();
        let (_repo, wt) = repo_with_worktree(&temp);

        let new_session_id = format!("fork-no-strand-{}", std::process::id());
        let req = CreateWorktreeFromWorktreeRequest {
            source_worktree_path: wt.to_string_lossy().into_owned(),
            new_session_id: new_session_id.clone(),
            copy_mode: WorktreeCopyMode::Dirty,
            git_ref: None,
            worktree_type: None,
            label: None,
            grove_worktree: None,
            cancellation_token: None,
            resolved_dest_path: None,
        };

        let result = prepare_worktree_from_worktree(&req).await;
        assert!(result.spawn_task, "fresh fork must request a spawn");
        assert!(
            matches!(result.response, Ok(CreateWorktreeResponse::Creating { .. })),
            "must report Creating"
        );
        assert!(
            !is_worktree_in_progress(&new_session_id).await,
            "fork prepare must not strand the in-progress marker (proxy wedge)"
        );
    }

    /// Keeps every status it is sent.
    #[derive(Clone, Default)]
    struct RecordingNotifier {
        statuses: std::sync::Arc<std::sync::Mutex<Vec<WorktreeStatus>>>,
    }

    #[async_trait::async_trait]
    impl WorktreeNotificationSender for RecordingNotifier {
        async fn send_worktree_status(&self, progress: WorktreeStatus) {
            self.statuses.lock().unwrap().push(progress);
        }
    }

    #[tokio::test]
    async fn r366_create_reports_hook_registration_conflict() {
        if fuigo_test_support::env::rerun_in_own_process() {
            return;
        }
        let _home = fuigo_test_support::FuigoHome::new();
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let dest = temp.path().join("checkout");
        std::fs::create_dir(&repo).unwrap();
        fuigo_test_utils::git::init_git_repo(&repo);
        std::fs::write(repo.join("tracked.txt"), "t").unwrap();
        fuigo_test_utils::git::git_commit_all(&repo, "initial");
        std::fs::create_dir(&dest).unwrap();
        let db = open_db().unwrap();
        db.register_hook_path(&dest, &repo, None).unwrap();
        std::fs::remove_dir(&dest).unwrap();
        let req = CreateWorktreeRequest {
            source_path: repo.to_string_lossy().into_owned(),
            worktree_path: Some(dest.to_string_lossy().into_owned()),
            session_id: "r366-create".into(),
            copy_mode: WorktreeCopyMode::Dirty,
            git_ref: None,
            copy_ignored_in_background: false,
            ignored_skip_patterns: vec![],
            worktree_type: None,
            label: None,
            grove_worktree: None,
        };
        let notifier = RecordingNotifier::default();
        create_worktree_async(req, notifier.clone(), BackgroundCopyContext::new()).await;
        let statuses = notifier.statuses.lock().unwrap();
        assert!(
            matches!(statuses.last(), Some(WorktreeStatus::Error { message, .. })
                if message.contains("overlaps a folder made by a WorktreeCreate hook")),
            "{statuses:?}"
        );
        assert!(db.hook_path(&dest).unwrap().is_some());
        assert!(db.get(dest.to_str().unwrap()).unwrap().is_none());
    }

    fn run_ignored_copy_with(block_dest_file: bool) -> Vec<WorktreeStatus> {
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};
        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let dest = temp.path().join("dest");
        std::fs::create_dir_all(repo.join("cache")).unwrap();
        std::fs::create_dir_all(dest.join("cache")).unwrap();
        init_git_repo(&repo);
        std::fs::write(repo.join(".gitignore"), "cache/\n").unwrap();
        std::fs::write(repo.join("tracked.txt"), "t").unwrap();
        git_commit_all(&repo, "initial");
        std::fs::write(repo.join("cache/ok.bin"), "1").unwrap();
        std::fs::write(repo.join("cache/blocked.bin"), "2").unwrap();
        if block_dest_file {
            // A directory where the file must go makes that one copy fail.
            std::fs::create_dir(dest.join("cache/blocked.bin")).unwrap();
        }
        let notifier = RecordingNotifier::default();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(run_background_ignored_copy(
            BackgroundCopyContext::new(),
            "s1".into(),
            repo.to_string_lossy().into_owned(),
            dest.to_string_lossy().into_owned(),
            vec![],
            notifier.clone(),
        ));
        notifier.statuses.lock().unwrap().clone()
    }

    #[test]
    fn background_ignored_copy_problem_reaches_the_completion_status_as_one_counted_notice() {
        fuigo_test_utils::require_git!();
        let statuses = run_ignored_copy_with(true);
        let json = statuses
            .iter()
            .map(|s| serde_json::to_string(s).unwrap())
            .find(|j| j.contains("ignoredCopyComplete"))
            .expect("a completion status");
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["warningCount"], 1, "{json}");
        let notice = v["notice"].as_str().expect("notice");
        assert!(notice.contains("1 file had a copy problem"), "{notice}");
        assert!(notice.contains("blocked.bin"), "{notice}");
        assert!(!notice.contains('\n'), "{notice}");
    }

    #[test]
    fn background_ignored_copy_without_problems_omits_the_warning_fields() {
        fuigo_test_utils::require_git!();
        let statuses = run_ignored_copy_with(false);
        let json = statuses
            .iter()
            .map(|s| serde_json::to_string(s).unwrap())
            .find(|j| j.contains("ignoredCopyComplete"))
            .expect("a completion status");
        assert!(!json.contains("warningCount"), "{json}");
        assert!(!json.contains("notice"), "{json}");
    }

    /// Counts terminal worktree statuses: one per creator that ran to completion.
    #[derive(Clone)]
    struct TerminalStatusCounter {
        terminal: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl WorktreeNotificationSender for TerminalStatusCounter {
        async fn send_worktree_status(&self, progress: WorktreeStatus) {
            if matches!(
                progress,
                WorktreeStatus::Created { .. }
                    | WorktreeStatus::Error { .. }
                    | WorktreeStatus::Cancelled { .. }
            ) {
                self.terminal
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    /// Two concurrent `create_worktree_async` calls for one session must dedup to a single creator.
    /// The loser bails (no second creation, no spurious terminal status) and the marker is cleared once the winner finishes.
    #[tokio::test]
    async fn concurrent_create_worktree_async_dedups_to_single_creator() {
        fuigo_test_utils::require_git!();
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};

        let temp = tempfile::TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        init_git_repo(&repo);
        std::fs::write(repo.join("tracked.txt"), "x").unwrap();
        git_commit_all(&repo, "initial");

        let session_id = format!("async-dedup-{}", std::process::id());
        let dest = temp.path().join("dedup-wt");
        let make_req = || CreateWorktreeRequest {
            session_id: session_id.clone(),
            source_path: repo.to_string_lossy().into_owned(),
            worktree_path: Some(dest.to_string_lossy().into_owned()),
            copy_mode: WorktreeCopyMode::Dirty,
            git_ref: None,
            copy_ignored_in_background: false,
            ignored_skip_patterns: vec![],
            worktree_type: None,
            label: None,
            grove_worktree: None,
        };
        let notifier = TerminalStatusCounter {
            terminal: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };

        tokio::join!(
            create_worktree_async(make_req(), notifier.clone(), BackgroundCopyContext::new()),
            create_worktree_async(make_req(), notifier.clone(), BackgroundCopyContext::new()),
        );

        assert_eq!(
            notifier.terminal.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "exactly one creator runs to a terminal status; the duplicate bails"
        );
        assert!(
            !is_worktree_in_progress(&session_id).await,
            "marker must be cleared after the winning creator completes"
        );
        assert!(
            dest.exists(),
            "the winning creator must have created the worktree"
        );
    }
    #[test]
    fn typed_name_that_is_taken_is_refused_and_named() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("feature-x")).unwrap();
        let err = resolve_worktree_dir_name(base.path(), Some("Feature X"))
            .expect_err("a taken typed name must be refused, not suffixed");
        let msg = err.to_string();
        assert!(
            msg.contains("feature-x"),
            "message must name the worktree: {msg}"
        );
        assert!(msg.contains("already"), "{msg}");
        assert!(!base.path().join("feature-x-2").exists());
    }

    #[test]
    fn typed_name_whose_folder_was_deleted_by_hand_is_reusable() {
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("feature-x")).unwrap();
        std::fs::remove_dir(base.path().join("feature-x")).unwrap();
        assert_eq!(
            resolve_worktree_dir_name(base.path(), Some("feature-x")).unwrap(),
            "feature-x"
        );
    }

    #[test]
    fn untyped_or_unusable_name_still_suffixes_on_collision() {
        let base = tempfile::tempdir().unwrap();
        assert_eq!(resolve_label_collision(base.path(), "a"), "a");
        std::fs::create_dir(base.path().join("a")).unwrap();
        assert_eq!(resolve_label_collision(base.path(), "a"), "a-2");
        // Nothing typed, or a name that sanitises to nothing, is auto-generated: it never refuses.
        for requested in [None, Some(""), Some("   "), Some("!!!")] {
            let name = resolve_worktree_dir_name(base.path(), requested).unwrap();
            assert!(!name.is_empty());
        }
    }

    #[tokio::test]
    async fn prepare_refuses_option_shaped_ref_and_name_before_touching_git() {
        let make = |git_ref: Option<&str>, label: Option<&str>| CreateWorktreeRequest {
            session_id: "refuse-dash".to_owned(),
            source_path: "/nonexistent-source".to_owned(),
            worktree_path: None,
            copy_mode: WorktreeCopyMode::Clean,
            git_ref: git_ref.map(str::to_owned),
            copy_ignored_in_background: false,
            ignored_skip_patterns: vec![],
            worktree_type: None,
            label: label.map(str::to_owned),
            grove_worktree: None,
        };
        for req in [
            make(Some("--upload-pack=x"), None),
            make(Some("-b"), None),
            make(None, Some("-x")),
        ] {
            let result = prepare_worktree_creation(&req).await;
            assert!(!result.spawn_task);
            let msg = result.response.expect_err("must be refused").to_string();
            assert!(msg.contains("may not begin with '-'"), "{msg}");
        }
    }

    #[test]
    fn sanitize_label_keeps_unicode_letters() {
        assert_eq!(sanitize_label("Caf\u{e9}"), "caf\u{e9}");
        assert_eq!(
            sanitize_label("\u{65e5}\u{672c}\u{8a9e} fix_1"),
            "\u{65e5}\u{672c}\u{8a9e}-fix-1"
        );
        assert_eq!(sanitize_label("na\u{ef}ve!?"), "na\u{ef}ve");
    }

    #[test]
    fn sanitize_label_truncates_on_a_char_boundary() {
        let long = "\u{e9}".repeat(100);
        let out = sanitize_label(&long);
        assert!(!out.is_empty());
        assert!(out.len() <= MAX_LABEL_LEN, "{} bytes", out.len());
        assert!(out.chars().all(|c| c == '\u{e9}'));
    }
}

#[cfg(test)]
mod removal_refusal_tests {
    use super::removal_refusal;
    use std::path::{Path, PathBuf};

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// A repository with one commit, and a linked worktree of it under `<home>/worktrees/demo/wt`.
    fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let root = tempfile::tempdir().expect("tempdir");
        let home = root.path().join("fuigo-home");
        let repo = root.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let wt = home.join("worktrees").join("demo").join("wt");
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feature",
                wt.to_str().unwrap(),
            ],
        );
        (root, home, repo, wt)
    }

    // Windows cannot say whether a process is inside a folder that has no record: see the Windows test below.
    #[cfg(not(windows))]
    #[test]
    fn a_clean_worktree_fuigo_created_may_be_removed() {
        let (_root, home, _repo, wt) = fixture();
        assert_eq!(removal_refusal(&wt, false, None, &home), None);
    }

    // Windows cannot say whether a process is inside a folder that has no record: see the Windows test below.
    #[cfg(not(windows))]
    #[test]
    fn uncommitted_changes_need_force() {
        let (_root, home, _repo, wt) = fixture();
        std::fs::write(wt.join("new.txt"), "unsaved").unwrap();
        let reason = removal_refusal(&wt, false, None, &home).expect("refused without -f");
        assert!(reason.contains("uncommitted changes"), "{reason}");
        assert!(reason.contains("--force"), "the remedy is named: {reason}");
        assert_eq!(
            removal_refusal(&wt, true, None, &home),
            None,
            "-f overrides dirty"
        );
    }

    /// Windows has no scan of working directories: only a creator known to have ended frees a worktree.
    #[cfg(windows)]
    #[test]
    fn a_worktree_is_removable_once_its_creator_has_ended() {
        let (_root, home, repo, wt) = fixture();
        #[allow(clippy::disallowed_methods)] // test-owned child, reaped on the next line
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit"])
            .spawn()
            .expect("spawn cmd");
        child.wait().unwrap();
        let mut record = fuigo_fast_worktree::WorktreeRecord {
            id: "wt".to_owned(),
            path: dunce::canonicalize(&wt).unwrap(),
            source_repo: repo,
            repo_name: "demo".to_owned(),
            kind: fuigo_fast_worktree::WorktreeKind::Session,
            creation_mode: "linked".to_owned(),
            git_ref: None,
            head_commit: None,
            session_id: None,
            creator_pid: Some(child.id()),
            created_at: 100,
            last_accessed_at: None,
            status: fuigo_fast_worktree::WorktreeStatus::Alive,
            metadata: None,
        };
        assert_eq!(removal_refusal(&wt, false, Some(&record), &home), None);
        std::fs::write(wt.join("new.txt"), "unsaved").unwrap();
        let dirty = removal_refusal(&wt, false, Some(&record), &home).expect("dirty");
        assert!(dirty.contains("uncommitted changes"), "{dirty}");
        record.creator_pid = Some(std::process::id());
        let busy = removal_refusal(&wt, false, Some(&record), &home).expect("creator runs");
        assert!(busy.contains("still running"), "{busy}");
        let unknown = removal_refusal(&wt, false, None, &home).expect("no record");
        assert!(unknown.contains("--force"), "{unknown}");
        assert_eq!(removal_refusal(&wt, true, None, &home), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_worktree_a_process_runs_in_needs_force() {
        let (_root, home, _repo, wt) = fixture();
        #[allow(clippy::disallowed_methods)] // test-owned child, killed and reaped below
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .current_dir(&wt)
            .spawn()
            .expect("spawn sleep");
        let refused = removal_refusal(&wt, false, None, &home);
        let forced = removal_refusal(&wt, true, None, &home);
        let _ = child.kill();
        let _ = child.wait();
        let reason = refused.expect("refused while in use");
        assert!(reason.contains("in use"), "{reason}");
        assert!(reason.contains("--force"), "{reason}");
        assert_eq!(forced, None, "-f overrides in use");
    }

    #[test]
    fn a_git_folder_and_a_repository_are_refused_even_with_force() {
        let (_root, home, repo, _wt) = fixture();
        let reason = removal_refusal(&repo.join(".git"), true, None, &home).expect(".git refused");
        assert!(reason.contains(".git"), "{reason}");
        let reason = removal_refusal(&repo.join(".git").join("refs"), true, None, &home)
            .expect("inside .git refused");
        assert!(reason.contains(".git"), "{reason}");
        let reason = removal_refusal(&repo, true, None, &home).expect("repository refused");
        assert!(reason.contains("git repository"), "{reason}");
        let bare = repo.parent().unwrap().join("bare.git");
        git(
            repo.parent().unwrap(),
            &["init", "-q", "--bare", bare.to_str().unwrap()],
        );
        let reason = removal_refusal(&bare, true, None, &home).expect("bare repository refused");
        assert!(reason.contains("git repository"), "{reason}");
    }

    #[test]
    fn a_directory_fuigo_did_not_create_is_refused_even_with_force() {
        let (root, home, _repo, _wt) = fixture();
        let stranger = root.path().join("my-documents");
        std::fs::create_dir_all(&stranger).unwrap();
        std::fs::write(stranger.join("thesis.txt"), "important").unwrap();
        let reason = removal_refusal(&stranger, true, None, &home).expect("not created by Fuigo");
        assert!(reason.contains("not a worktree Fuigo created"), "{reason}");
        let reason = removal_refusal(&stranger, false, None, &home).expect("not created by Fuigo");
        assert!(reason.contains("not a worktree Fuigo created"), "{reason}");
    }
}

#[cfg(test)]
#[path = "apply_tests.rs"]
mod apply_tests;
