use super::{PersistedData, SessionUpdateEnvelope, StorageAdapter};
use crate::sampling::types::ChatRequestMessage;
use crate::sampling::{ContentPart, ConversationItem};
use crate::session::info::Info;
use crate::session::persistence::{
    CHAT_FORMAT_VERSION, RecentSessionSelection, Summary, read_summary_from_dir,
};
use crate::tools::todo::TodoState;
use agent_client_protocol as acp;
use async_trait::async_trait;
use fs2::FileExt;
use fuigo_chat_state::StrictAppendAck;
use fuigo_workspace::session::file_state::RewindPoint;
use std::fs::OpenOptions;
use std::io::{self, BufRead, Read, Seek, Write};
use std::path::{Path, PathBuf};

const BTW_HISTORY_FILE: &str = "btw_history.jsonl";

const FILE_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Test seam: a shorter wait when a test asks for one.
#[cfg(test)]
pub(crate) static REWRITE_LOCK_WAIT_OVERRIDE_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Test seam: how many times a rewriter found the rewrite lock held by another (a test waits for this to know that a
/// second rewriter is queued behind the first).
#[cfg(test)]
pub(crate) static REWRITE_LOCK_CONTENDED: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn rewrite_lock_wait() -> std::time::Duration {
    #[cfg(test)]
    if let ms @ 1.. = REWRITE_LOCK_WAIT_OVERRIDE_MS.load(std::sync::atomic::Ordering::Relaxed) {
        return std::time::Duration::from_millis(ms);
    }
    FILE_LOCK_WAIT
}
mod copy;

/// A lock file that is locked, released explicitly when this is dropped. A `flock` belongs to the open file
/// description, so a child that another thread forks (`Command::spawn`) between our open and its exec holds a copy of
/// the descriptor and, if we only closed ours, keeps the lock alive until it execs: a rewind that has finished (or a
/// reconcile that has) would still look "running" to the next check (R-flake-rewind).
#[derive(Debug)]
pub(crate) struct HeldLock(fuigo_session_writer::SessionLock);

impl HeldLock {
    /// Wrap `lock` (a writer's sidecar, or a file opened by path), on which the caller has just taken a lock.
    pub(crate) fn new(lock: impl Into<fuigo_session_writer::SessionLock>) -> Self {
        Self(lock.into())
    }
}

impl std::ops::Deref for HeldLock {
    type Target = fuigo_session_writer::SessionLock;
    fn deref(&self) -> &fuigo_session_writer::SessionLock {
        &self.0
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
pub(crate) mod compaction_witness;
pub(crate) mod load_repair;
pub(crate) mod rewind_reconcile;
mod summary_defer;
#[derive(Clone)]
enum SessionDirMode {
    FromRoot(PathBuf),
    Explicit(PathBuf),
}
#[derive(Clone, Copy)]
pub(crate) enum AppendDurability {
    Buffered,
    Durable,
}
/// The adapter's writer (design F5 §5.5, §6.1).
#[derive(Default)]
enum WriterSlot {
    /// An unowned adapter (listing, preview, rename).
    #[default]
    Unowned,
    Held(fuigo_session_writer::SessionWriter),
    /// The session ended or closed: the clone is gone and every later write is refused.
    Released,
}
/// JSONL storage under `{root}/sessions/{url_encoded_cwd}/{session_id}/`.
#[derive(Clone)]
pub struct JsonlStorageAdapter {
    dir_mode: SessionDirMode,
    /// The session's writer (design F5 §5.5): the persistence task's adapter carries a clone of the live writer, and
    /// every write of a session file goes through it (`Access::Owner`). `None`: an unowned adapter (listing, preview,
    /// rename); a write through it is refused (F5-C4), except the sanctioned summary RMW.
    /// Shared by every clone of this adapter, so one release (the session's end or close, §6.1) drops the writer for
    /// all of them even while other holders of the persistence task live.
    writer: std::sync::Arc<parking_lot::Mutex<WriterSlot>>,
    #[cfg(test)]
    update_append_probe: Option<std::sync::Arc<AppendProbe>>,
    #[cfg(test)]
    session_sync_probe: Option<std::sync::Arc<SessionSyncProbe>>,
    #[cfg(test)]
    file_sync_probe: Option<std::sync::Arc<FileSyncProbe>>,
    #[cfg(test)]
    parent_sync_probe: Option<std::sync::Arc<ParentSyncProbe>>,
}
#[cfg(test)]
type AppendProbe = dyn Fn(AppendDurability) -> io::Result<()> + Send + Sync;
#[cfg(test)]
type SessionSyncProbe = dyn Fn(super::SessionFileSet) -> io::Result<()> + Send + Sync;
#[cfg(test)]
type FileSyncProbe = dyn Fn() -> io::Result<()> + Send + Sync;
#[cfg(test)]
type ParentSyncProbe = dyn Fn() -> io::Result<()> + Send + Sync;
/// `Committed` means `write_all` succeeded: the record is in the file (at least the page cache) and a later fsync can still make it durable.
#[derive(Debug)]
enum AppendLineError {
    NotCommitted(io::Error),
    Committed(io::Error),
}
impl AppendLineError {
    fn into_io_error(self) -> io::Error {
        match self {
            Self::NotCommitted(error) | Self::Committed(error) => error,
        }
    }
    fn into_update_error(self) -> super::AppendUpdateError {
        match self {
            Self::NotCommitted(error) => super::AppendUpdateError::NotCommitted(error),
            Self::Committed(error) => super::AppendUpdateError::Committed(error),
        }
    }
}
impl std::fmt::Display for AppendLineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCommitted(error) | Self::Committed(error) => error.fmt(formatter),
        }
    }
}
impl Default for JsonlStorageAdapter {
    fn default() -> Self {
        Self::new()
    }
}
impl JsonlStorageAdapter {
    pub fn new() -> Self {
        Self {
            dir_mode: SessionDirMode::FromRoot(crate::util::fuigo_home::fuigo_home()),
            writer: Default::default(),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
        }
    }
    pub fn with_root(root_dir: PathBuf) -> Self {
        Self {
            dir_mode: SessionDirMode::FromRoot(root_dir),
            writer: Default::default(),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
        }
    }
    /// Create an adapter that writes directly to `session_dir`, bypassing the `{root}/sessions/{cwd}/{id}/` path computation.
    /// Subagent child sessions use this (top-level dirs; only their metadata nests under the parent's session dir).
    pub fn with_explicit_session_dir(session_dir: PathBuf) -> Self {
        Self {
            dir_mode: SessionDirMode::Explicit(session_dir),
            writer: Default::default(),
            #[cfg(test)]
            update_append_probe: None,
            #[cfg(test)]
            session_sync_probe: None,
            #[cfg(test)]
            file_sync_probe: None,
            #[cfg(test)]
            parent_sync_probe: None,
        }
    }
    #[cfg(test)]
    pub(crate) fn with_update_append_probe(
        session_dir: PathBuf,
        append_probe: impl Fn(AppendDurability) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            dir_mode: SessionDirMode::Explicit(session_dir),
            writer: Default::default(),
            update_append_probe: Some(std::sync::Arc::new(append_probe)),
            session_sync_probe: None,
            file_sync_probe: None,
            parent_sync_probe: None,
        }
    }
    /// [`Self::with_update_append_probe`] plus a probe observing (and able to fail) every [`StorageAdapter::sync_session_files_selected`] barrier.
    /// That probe receives the file set the barrier flushes.
    #[cfg(test)]
    pub(crate) fn with_probes(
        session_dir: PathBuf,
        append_probe: impl Fn(AppendDurability) -> io::Result<()> + Send + Sync + 'static,
        session_sync_probe: impl Fn(super::SessionFileSet) -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        Self {
            dir_mode: SessionDirMode::Explicit(session_dir),
            writer: Default::default(),
            update_append_probe: Some(std::sync::Arc::new(append_probe)),
            session_sync_probe: Some(std::sync::Arc::new(session_sync_probe)),
            file_sync_probe: None,
            parent_sync_probe: None,
        }
    }
    /// Fail (or observe) the per-append file barrier after `write_all`.
    #[cfg(test)]
    pub(crate) fn with_file_sync_probe(
        mut self,
        file_sync_probe: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.file_sync_probe = Some(std::sync::Arc::new(file_sync_probe));
        self
    }
    /// Fail (or observe) the first-create `summary.json` parent-directory sync.
    #[cfg(test)]
    pub(crate) fn with_parent_sync_probe(
        mut self,
        parent_sync_probe: impl Fn() -> io::Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.parent_sync_probe = Some(std::sync::Arc::new(parent_sync_probe));
        self
    }
    /// Fork bootstrap and subagent resume use this to load a conversation from its directory.
    ///
    /// A history that was damaged (the reader skipped an unreadable line, or an earlier load did and kept its raw file as
    /// `.corrupt`) is handed back repaired, as a session's own load repairs it (P96): a tool result whose call was lost
    /// would make the provider reject every request. The repair is in memory. The file keeps the unreadable line's raw
    /// text in the reader's `.corrupt` copy, and a subagent's session is rewritten from this history when it resumes, so
    /// the `.pre-repair` backup a user's session gets is not made here (P123, K14).
    ///
    /// `repair`: the writer that owns `dir` (the subagent bootstrap's claim on the child, design F5 §5.5); the reader's
    /// `.corrupt` copy is made through it, and without one nothing is written.
    pub fn load_chat_history_from_dir(
        &self,
        dir: &std::path::Path,
        repair: Option<&fuigo_session_writer::SessionWriter>,
    ) -> std::io::Result<Vec<ConversationItem>> {
        let chat_file = dir.join(super::CHAT_HISTORY_FILE);
        let (mut items, skipped_lines) =
            self.read_chat_history_counting_with(chat_file.clone(), CHAT_FORMAT_VERSION, repair)?;
        if skipped_lines > 0 || load_repair::quarantine_of_earlier_load(&chat_file).is_some() {
            let report = fuigo_chat_state::compaction_utils::repair_history(&mut items);
            if report.changed() {
                tracing::warn!(
                    path = %chat_file.display(),
                    skipped_lines,
                    duplicates_removed = report.duplicates_removed,
                    stripped_tool_result_ids = ?report.stripped_tool_result_ids,
                    synthetic_results_inserted = report.synthetic_results_inserted,
                    "loaded a damaged chat history and repaired it in memory"
                );
            }
        }
        Ok(items)
    }
    /// The folder this adapter keeps `info`'s session in.
    pub fn session_dir(&self, info: &Info) -> PathBuf {
        match &self.dir_mode {
            SessionDirMode::FromRoot(root) => {
                crate::util::fuigo_home::sessions_cwd_dir_in(root, &info.cwd)
                    .join(info.id.to_string())
            }
            SessionDirMode::Explicit(dir) => dir.clone(),
        }
    }
    /// This adapter, writing as `writer` (design F5 §5.5): the persistence task's adapter.
    pub fn with_writer(mut self, writer: fuigo_session_writer::SessionWriter) -> Self {
        self.writer = std::sync::Arc::new(parking_lot::Mutex::new(WriterSlot::Held(writer)));
        self
    }
    /// Drop this adapter's writer clone now, for every clone of the adapter (F5-C5, §6.1): the session ended or
    /// closed. Later writes are refused.
    pub(crate) fn release_writer_slot(&self) {
        let released = std::mem::replace(&mut *self.writer.lock(), WriterSlot::Released);
        if let WriterSlot::Held(writer) = &released {
            // Backstop (F2): the persistence task flushes held summary counts before it releases.
            if summary_defer::has_pending(writer.dir()) {
                let mut patch = super::summary_write::SummaryPatch::default();
                summary_defer::take_into(writer.dir(), &mut patch);
                if let Err(error) = super::summary_write::apply_patch_locked(writer, &patch) {
                    tracing::warn!(%error, "could not write held summary counts at release");
                }
            }
            summary_defer::forget(writer.dir());
        }
        drop(released);
    }
    /// The writer of `info`'s session folder, for a write (F5-C4: never by path). No writer, or a writer of another
    /// folder: refused, nothing written. Unit tests that drive an adapter directly get a writer claimed for the folder.
    /// The writer this adapter holds for `info`'s folder, if any (never a test fallback claim).
    pub(crate) fn held_writer(&self, info: &Info) -> Option<fuigo_session_writer::SessionWriter> {
        let dir = self.session_dir(info);
        match &*self.writer.lock() {
            WriterSlot::Held(writer) if writer.dir() == dir => Some(writer.clone()),
            _ => None,
        }
    }
    pub(crate) fn owner(&self, info: &Info) -> io::Result<fuigo_session_writer::SessionWriter> {
        let dir = self.session_dir(info);
        match &*self.writer.lock() {
            WriterSlot::Held(writer) if writer.dir() == dir => Ok(writer.clone()),
            WriterSlot::Held(writer) => Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "the session writer holds {}, not {}",
                    writer.dir().display(),
                    dir.display()
                ),
            )),
            WriterSlot::Released => Err(no_writer_error(&dir)),
            #[cfg(test)]
            WriterSlot::Unowned if !test_no_writer_fallback() => {
                // A fresh id per write: a test may hold one writer while the adapter claims another for the folder.
                fuigo_session_writer::SessionWriter::try_claim(
                    uuid::Uuid::now_v7().to_string(),
                    dir,
                )
                .map_err(|_busy| io::Error::other(crate::session::session_writer_lock::OPEN_HERE))
            }
            WriterSlot::Unowned => Err(no_writer_error(&dir)),
        }
    }
    /// Create `info`'s session dir owner-only and durable.
    /// `FromRoot` also makes the `<encoded-cwd>` dir and the sessions root owner-only; `Explicit` parents are caller-owned.
    fn create_session_dir_owner_only(&self, info: &Info) -> io::Result<PathBuf> {
        let dir = self.session_dir(info);
        // F5-C4: the `<encoded-cwd>` parent and the sessions root are not a session folder (they hold many); the
        // session folder itself is created by its writer (owner-only, durable) as it attaches the hold.
        if let SessionDirMode::FromRoot(root) = &self.dir_mode
            && let Ok(cwd_dir) =
                crate::util::fuigo_home::ensure_sessions_cwd_dir_in(root, &info.cwd)
        {
            super::sync_cwd_marker_if_present(&cwd_dir)?;
        }
        // An existing folder loosened on disk (an older fuigo) is made owner-only again, as before F5-C4.
        self.owner(info)?.ensure_folder_owner_only_sync()?;
        Ok(dir)
    }
    pub(super) fn updates_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::UPDATES_FILE)
    }
    fn chat_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::CHAT_HISTORY_FILE)
    }
    /// Rebuild an empty or missing `chat_history.jsonl` from `updates.jsonl`, through `repair` (design F5 §5.7). No
    /// repair writer (a reader that found the session owned by a live writer): the rebuild stays in memory and its
    /// bytes come back for the load to read, so the history is the same and nothing is written.
    fn ensure_chat_history(
        &self,
        info: &Info,
        chat_format_version: u8,
        access: super::Access<'_>,
        repair: Option<&fuigo_session_writer::SessionWriter>,
    ) -> io::Result<Option<Vec<u8>>> {
        if chat_format_version != crate::session::persistence::CHAT_FORMAT_VERSION {
            return Ok(None);
        }
        let chat_file = self.chat_file(info);
        if std::fs::metadata(&chat_file).map(|m| m.len()).unwrap_or(0) == 0 {
            let in_memory = || {
                super::chat_rebuild::build_chat_history(&self.session_dir(info))
                    .map(|built| built.map(|(bytes, _count)| bytes))
            };
            let Some(writer) = repair else {
                return in_memory();
            };
            match super::chat_rebuild::rebuild_chat_history(writer) {
                Ok(_) => {}
                Err(error) if access.reads_on_after(&error) => {
                    tracing::debug!(session_id = %info.id, "chat history rebuild not persisted: the session is open elsewhere");
                    return in_memory();
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }
    fn summary_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::SUMMARY_FILE)
    }
    fn summary_lock_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info)
            .join(format!("{}.lock", super::SUMMARY_FILE))
    }
    fn plan_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::PLAN_FILE)
    }
    fn plan_mode_state_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::PLAN_MODE_FILE)
    }
    fn signals_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::SIGNALS_FILE)
    }
    fn usage_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::USAGE_FILE)
    }
    fn announcement_state_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::ANNOUNCEMENT_STATE_FILE)
    }
    fn goal_mode_state_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(super::GOAL_STATE_FILE)
    }
    fn workflows_dir(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join("workflows")
    }
    fn workflow_run_dir(&self, info: &Info, run_id: &str) -> io::Result<PathBuf> {
        crate::session::workflow::store::validate_run_id(run_id)?;
        Ok(self.workflows_dir(info).join(run_id))
    }
    fn workflow_run_state_file(&self, info: &Info, run_id: &str) -> io::Result<PathBuf> {
        Ok(self.workflow_run_dir(info, run_id)?.join("state.json"))
    }
    fn rewind_points_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join("rewind_points.jsonl")
    }
    fn feedback_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join("feedback.jsonl")
    }
    fn btw_history_file(&self, info: &Info) -> PathBuf {
        self.session_dir(info).join(BTW_HISTORY_FILE)
    }
    /// Both `list_sessions` (full scan) and `list_sessions_recent` (mtime-based tail) share this.
    fn scan_session_dirs(&self, cwd: Option<&str>) -> io::Result<(Vec<PathBuf>, usize)> {
        let root_dir = match &self.dir_mode {
            SessionDirMode::FromRoot(root) => root,
            SessionDirMode::Explicit(_) => return Ok((Vec::new(), 0)),
        };
        crate::session::storage::relocation::RelocationView::load(root_dir)
            .and_then(|view| Ok((view.session_dirs(cwd)?, view.skipped_summaries(cwd))))
            .map_err(io::Error::other)
    }
    pub(crate) async fn list_sessions_with_skipped(
        &self,
        cwd: Option<&str>,
    ) -> io::Result<(Vec<Summary>, usize)> {
        let adapter = self.clone();
        let cwd = cwd.map(str::to_owned);
        tokio::task::spawn_blocking(move || adapter.list_sessions_sync(cwd.as_deref(), None))
            .await
            .map_err(io::Error::other)?
    }
    pub(crate) fn list_sessions_sync(
        &self,
        cwd: Option<&str>,
        startup_selection: Option<RecentSessionSelection>,
    ) -> io::Result<(Vec<Summary>, usize)> {
        let (session_dirs, mut skipped) = self.scan_session_dirs(cwd)?;
        let mut summaries = Vec::new();
        for session_dir in session_dirs {
            let Ok(mut summary) = read_summary_from_dir(&session_dir) else {
                skipped += 1;
                continue;
            };
            if summary.is_hidden() {
                continue;
            }
            let matches_directory = |summary: &Summary| {
                session_dir.file_name().and_then(|name| name.to_str())
                    == Some(summary.info.id.0.as_ref())
            };
            let eligible = |selection: RecentSessionSelection, summary: &Summary| {
                selection.admits(summary) && !summary.is_unused_optimistic_husk()
            };
            if let Some(selection) = startup_selection
                && !matches_directory(&summary)
            {
                skipped += usize::from(eligible(selection, &summary));
                continue;
            }
            super::summary_write::repair_untagged_worktree_summary(&mut summary, |info| {
                self.listing_heal_writer(info, &session_dir)
            });
            if let Some(selection) = startup_selection {
                if !eligible(selection, &summary) {
                    continue;
                }
                if !matches_directory(&summary) {
                    skipped += 1;
                    continue;
                }
            }
            summaries.push(summary);
        }
        summaries.sort_by_cached_key(|s| {
            (
                std::cmp::Reverse(s.last_active_at.unwrap_or(s.updated_at)),
                s.info.id.0.to_string(),
            )
        });
        Ok((summaries, skipped))
    }
    /// Extra `summary.json` reads allowed past `limit` while skipping hidden/headless rows.
    /// The slack lets a mixed store still fill a page without scanning a headless-dominated tree.
    const RECENT_LIST_READ_SLACK: usize = 8;
    /// List the N most recently modified session summaries across all workspaces.
    ///
    /// Instead of reading every `summary.json` (expensive at scale, ~12K files), this stats each file to get its mtime.
    /// It then sorts by mtime and reads newest-first only until `limit` rows are kept.
    /// On a machine with ~12K sessions this reduces cold-boot `workspace_list` from ~3s to ~200ms.
    /// Final order among candidates uses `last_active_at` else `updated_at`.
    pub async fn list_sessions_recent(&self, limit: usize) -> io::Result<Vec<Summary>> {
        let adapter = self.clone();
        tokio::task::spawn_blocking(move || adapter.list_sessions_recent_sync(limit))
            .await
            .map_err(io::Error::other)?
    }
    fn list_sessions_recent_sync(&self, limit: usize) -> io::Result<Vec<Summary>> {
        let (session_dirs, _) = self.scan_session_dirs(None)?;
        let mut candidates: Vec<(PathBuf, std::time::SystemTime)> =
            Vec::with_capacity(session_dirs.len());
        for session_dir in session_dirs {
            let summary_path = session_dir.join(super::SUMMARY_FILE);
            if let Ok(meta) = std::fs::metadata(&summary_path)
                && let Ok(mtime) = meta.modified()
            {
                candidates.push((summary_path, mtime));
            }
        }
        candidates.sort_unstable_by(|a, b| b.1.cmp(&a.1));
        let max_reads = limit
            .saturating_mul(Self::RECENT_LIST_READ_SLACK)
            .max(limit);
        let mut summaries = Vec::with_capacity(limit.min(candidates.len()));
        for (reads, (summary_path, _)) in candidates.into_iter().enumerate() {
            if summaries.len() == limit || reads >= max_reads {
                break;
            }
            match std::fs::read(&summary_path) {
                Ok(bytes) => {
                    if let Ok(mut summary) = serde_json::from_slice::<Summary>(&bytes)
                        && !summary.is_hidden()
                        && !summary.is_headless()
                    {
                        let session_dir =
                            summary_path.parent().unwrap_or(&summary_path).to_path_buf();
                        super::summary_write::repair_untagged_worktree_summary(
                            &mut summary,
                            |info| self.listing_heal_writer(info, &session_dir),
                        );
                        if !summary.is_unused_optimistic_husk() {
                            summaries.push(summary);
                        }
                    }
                }
                Err(_) => continue,
            }
        }
        summaries.sort_by_cached_key(|s| {
            (
                std::cmp::Reverse(s.last_active_at.unwrap_or(s.updated_at)),
                s.info.id.0.to_string(),
            )
        });
        Ok(summaries)
    }
    async fn append_jsonl<T: serde::Serialize>(
        &self,
        w: fuigo_session_writer::SessionWriter,
        path: PathBuf,
        data: &T,
    ) -> io::Result<()> {
        self.append_jsonl_with_durability(w, path, data, AppendDurability::Buffered)
            .await
    }
    async fn append_jsonl_with_durability<T: serde::Serialize>(
        &self,
        w: fuigo_session_writer::SessionWriter,
        path: PathBuf,
        data: &T,
        durability: AppendDurability,
    ) -> io::Result<()> {
        let mut line =
            serde_json::to_vec(data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        Self::append_jsonl_line_blocking(w, path, line, durability).await
    }
    async fn append_jsonl_line_blocking(
        w: fuigo_session_writer::SessionWriter,
        path: PathBuf,
        line: Vec<u8>,
        durability: AppendDurability,
    ) -> io::Result<()> {
        tokio::task::spawn_blocking(move || {
            Self::append_jsonl_line_sync(&w, &path, line, durability)
        })
        .await
        .map_err(io::Error::other)?
    }
    /// Flush an existing session file through the writer (no content change).
    async fn sync_file_path_durable(
        w: fuigo_session_writer::SessionWriter,
        path: PathBuf,
    ) -> io::Result<()> {
        tokio::task::spawn_blocking(move || w.sync_existing_sync(w.rel_of(&path)?))
            .await
            .map_err(io::Error::other)?
    }
    /// Append one JSONL record, healing a torn tail before writing.
    ///
    /// Appends are not crash-atomic: a process kill / `ENOSPC` mid-`write_all` leaves the file ending in a *partial* record with no trailing newline.
    /// The next record's plain `O_APPEND` write would then concatenate onto that partial line.
    /// The merged line fails to parse (``expected `,` or `}` at line 1 column N``).
    ///
    /// Before writing, check the last byte: if it isn't `\n`, prepend one so the torn record is terminated as its own (single) corrupt line.
    /// This bounds the damage of any torn write to exactly one record, which the lenient readers (e.g. [`Self::read_chat_history_sync`]) then skip.
    fn append_jsonl_line_sync(
        w: &fuigo_session_writer::SessionWriter,
        path: &Path,
        line: Vec<u8>,
        durability: AppendDurability,
    ) -> io::Result<()> {
        Self::append_jsonl_line_sync_with(
            w,
            path,
            line,
            durability,
            Self::sync_file_durable,
            || Self::sync_parent_directory(path),
        )
        .map_err(AppendLineError::into_io_error)
    }
    fn append_jsonl_line_sync_with(
        w: &fuigo_session_writer::SessionWriter,
        path: &Path,
        line: Vec<u8>,
        durability: AppendDurability,
        sync_file: impl FnMut(&fuigo_session_writer::AtRestAppend) -> io::Result<()>,
        sync_parent: impl FnMut() -> io::Result<()>,
    ) -> Result<(), AppendLineError> {
        let lock = Self::lock_append(w, path).map_err(AppendLineError::NotCommitted)?;
        let result =
            Self::append_jsonl_line_locked(w, path, line, durability, sync_file, sync_parent);
        drop(lock);
        result
    }
    /// [`Self::append_jsonl_line_sync_with`] for a caller that already holds `path`'s append lock (P164: taken with a
    /// bounded wait).
    fn append_jsonl_line_locked(
        w: &fuigo_session_writer::SessionWriter,
        path: &Path,
        mut line: Vec<u8>,
        durability: AppendDurability,
        mut sync_file: impl FnMut(&fuigo_session_writer::AtRestAppend) -> io::Result<()>,
        mut sync_parent: impl FnMut() -> io::Result<()>,
    ) -> Result<(), AppendLineError> {
        debug_assert!(line.ends_with(b"\n"), "JSONL record must end with \\n");
        let rel = w.rel_of(path).map_err(AppendLineError::NotCommitted)?;
        w.with_append_file(rel, |file| {
            let len = file
                .metadata()
                .map_err(AppendLineError::NotCommitted)?
                .len();
            if len > 0 {
                file.seek(io::SeekFrom::Start(len - 1))
                    .map_err(AppendLineError::NotCommitted)?;
                let mut last = [0u8; 1];
                file.read_exact(&mut last)
                    .map_err(AppendLineError::NotCommitted)?;
                if last[0] != b'\n' {
                    tracing::warn!(
                        path = %path.display(),
                        "jsonl file has a torn trailing line (previous append crashed mid-write?); terminating it before appending"
                    );
                    line.insert(0, b'\n');
                }
            }
            file.write_all(&line)
                .map_err(AppendLineError::NotCommitted)?;
            file.flush().map_err(AppendLineError::Committed)?;
            if matches!(durability, AppendDurability::Durable) {
                sync_file(file).map_err(AppendLineError::Committed)?;
                sync_parent().map_err(AppendLineError::Committed)?;
            }
            Ok(())
        })
        .map_err(AppendLineError::NotCommitted)?
    }
    async fn append_cwd_switch_with_bookkeeping(
        &self,
        info: &Info,
        message: &ConversationItem,
    ) -> Result<StrictAppendAck, super::AppendCwdSwitchError> {
        let path = self.chat_file(info);
        let mut line = serde_json::to_vec(message).map_err(|error| {
            super::AppendCwdSwitchError::NotCommitted(io::Error::new(
                io::ErrorKind::InvalidData,
                error,
            ))
        })?;
        line.push(b'\n');
        let generation = message
            .working_directory_switch_generation()
            .filter(|generation| *generation > 0)
            .ok_or_else(|| {
                super::AppendCwdSwitchError::NotCommitted(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "working-directory switch item must carry a nonzero generation",
                ))
            })?;
        let w = self
            .owner(info)
            .map_err(super::AppendCwdSwitchError::NotCommitted)?;
        let summary_writer = w.clone();
        let disposition = tokio::task::spawn_blocking(move || {
            Self::append_cwd_switch_line_sync_with(
                &w,
                &path,
                line,
                generation,
                Self::sync_file_durable,
                || Self::sync_parent_directory(&path),
            )
        })
        .await
        .map_err(|error| super::AppendCwdSwitchError::NotCommitted(io::Error::other(error)))??;
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                record_activity: matches!(&disposition, StrictAppendAck::Appended),
                chat_messages: matches!(&disposition, StrictAppendAck::Appended)
                    .then_some(super::summary_write::CounterOp::Increment(1)),
                chat_format_version: Some(CHAT_FORMAT_VERSION),
                cwd_switch_bookkeeping_generation: Some(generation),
                ..Default::default()
            },
        )
        .await
        .map_err(|source| super::AppendCwdSwitchError::Committed {
            acknowledgement: disposition.clone(),
            source,
        })?;
        Self::sync_file_path_durable(summary_writer, self.summary_file(info))
            .await
            .map_err(|source| super::AppendCwdSwitchError::Committed {
                acknowledgement: disposition.clone(),
                source,
            })?;
        Ok(disposition)
    }
    fn find_cwd_switch_generation(
        path: &Path,
        generation: u64,
    ) -> io::Result<Option<ConversationItem>> {
        let contents = match std::fs::read(path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(contents.split(|byte| *byte == b'\n').find_map(|line| {
            let item = serde_json::from_slice::<ConversationItem>(line).ok()?;
            (item.working_directory_switch_generation() == Some(generation)).then_some(item)
        }))
    }
    pub(crate) fn append_cwd_switch_line_sync_with(
        w: &fuigo_session_writer::SessionWriter,
        path: &Path,
        mut line: Vec<u8>,
        generation: u64,
        mut sync_file: impl FnMut(&fuigo_session_writer::AtRestAppend) -> io::Result<()>,
        mut sync_parent: impl FnMut() -> io::Result<()>,
    ) -> Result<StrictAppendAck, super::AppendCwdSwitchError> {
        let lock = Self::lock_append(w, path).map_err(super::AppendCwdSwitchError::NotCommitted)?;
        let result = (|| {
            if let Some(authoritative) = Self::find_cwd_switch_generation(path, generation)
                .map_err(super::AppendCwdSwitchError::NotCommitted)?
            {
                return Ok(StrictAppendAck::AlreadyPresent(authoritative));
            }
            let rel = w
                .rel_of(path)
                .map_err(super::AppendCwdSwitchError::NotCommitted)?;
            w.with_append_file(rel, |file| {
                let len = file
                    .metadata()
                    .map_err(super::AppendCwdSwitchError::NotCommitted)?
                    .len();
                if len > 0 {
                    file.seek(io::SeekFrom::Start(len - 1))
                        .map_err(super::AppendCwdSwitchError::NotCommitted)?;
                    let mut last = [0u8; 1];
                    file.read_exact(&mut last)
                        .map_err(super::AppendCwdSwitchError::NotCommitted)?;
                    if last[0] != b'\n' {
                        line.insert(0, b'\n');
                    }
                }
                file.write_all(&line)
                    .map_err(super::AppendCwdSwitchError::NotCommitted)?;
                file.flush()
                    .map_err(|source| super::AppendCwdSwitchError::Committed {
                        acknowledgement: StrictAppendAck::Appended,
                        source,
                    })?;
                sync_file(file).map_err(|source| super::AppendCwdSwitchError::Committed {
                    acknowledgement: StrictAppendAck::Appended,
                    source,
                })?;
                Ok(())
            })
            .map_err(super::AppendCwdSwitchError::NotCommitted)??;
            sync_parent().map_err(|source| super::AppendCwdSwitchError::Committed {
                acknowledgement: StrictAppendAck::Appended,
                source,
            })?;
            Ok(StrictAppendAck::Appended)
        })();
        drop(lock);
        result
    }
    /// Lock tail healing, append, and barriers through `<target>.jsonl.lock`.
    /// Full-file [`Self::write_jsonl`] atomic-rename rewrites bypass this append-only lock.
    fn lock_append(w: &fuigo_session_writer::SessionWriter, path: &Path) -> io::Result<HeldLock> {
        let lock = w.open_lock(w.rel_of(&path.with_extension("jsonl.lock"))?)?;
        lock.lock_exclusive()?;
        Ok(HeldLock::new(lock))
    }
    /// Tests: hold `<path>.jsonl.lock` as a contender would, by path.
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
    )]
    #[cfg(test)]
    pub(crate) fn lock_append_by_path(path: &Path) -> io::Result<HeldLock> {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.with_extension("jsonl.lock"))?;
        lock.lock_exclusive()?;
        Ok(HeldLock::new(lock))
    }
    /// The durable sync of a JSONL append (S2: the append hatch hands out an `AtRestAppend`, never the `File`); one full
    /// flush, as `sync_file_durable` (`File::sync_all` is `F_FULLFSYNC` on Apple targets).
    fn sync_file_durable(file: &fuigo_session_writer::AtRestAppend) -> io::Result<()> {
        file.sync_all()
    }
    fn sync_parent_directory(path: &Path) -> io::Result<()> {
        super::sync_parent_dir_durable(path)
    }
    /// Write a full JSONL file (rewriting all items), crash-atomically: serialize to a temp file then rename over the target.
    /// A crash / `ENOSPC` mid-write therefore can't truncate the existing file (e.g. lose `rewind_points.jsonl` history).
    async fn write_jsonl<T: serde::Serialize>(
        &self,
        w: &fuigo_session_writer::SessionWriter,
        path: PathBuf,
        items: &[T],
    ) -> io::Result<()> {
        super::write_bytes_atomic_as_async(w, &path, super::to_jsonl_bytes(items)?).await
    }
    /// Rewrite `rewind_points.jsonl` crash-atomically through `edit`, which sees every line, damaged ones included.
    ///
    /// The append lock (`rewind_points.jsonl.lock`, which every append takes exclusively) is held from the read to the
    /// rename, so a row another process appends meanwhile waits and lands after the rewrite instead of being overwritten
    /// by it (P123; before, the read and the rename were separate and such a row was lost). Two rewriters (two Fuigo
    /// processes) exclude each other through the rewrite lock, taken first (P140, K19). A Fuigo older than P140 does not
    /// take it, so a rewrite by one of those can still race a rewrite by a newer one.
    async fn rewrite_rewind_points(
        &self,
        info: &Info,
        edit: impl FnOnce(
            Vec<fuigo_workspace::session::file_state::RewindPointsLine>,
        ) -> Vec<fuigo_workspace::session::file_state::RewindPointsLine>
        + Send
        + 'static,
    ) -> io::Result<()> {
        let path = self.rewind_points_file(info);
        let w = self.owner(info)?;
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            // Bounded: this runs on the persistence actor's queue, so a holder that is stuck (another process suspended
            // inside its append) must not hold every later write and flush hostage. A lock file that cannot be opened
            // at all leaves the rewrite unlocked, as it was before the lock was taken (the readers do the same).
            // The rewrite lock comes first (P140), then the append lock; one deadline covers both. Dropping the rewrite
            // lock file handle releases it on every path, including an error from the second lock.
            let deadline = std::time::Instant::now() + rewrite_lock_wait();
            let _rewrite_lock = Self::lock_rewrite_bounded(&path, deadline)?;
            let lock =
                Self::lock_bounded(&path, path.with_extension("jsonl.lock"), true, deadline)?;
            let result =
                Self::rewrite_rewind_points_locked(&w, &path, lock.is_some(), edit, |_, _| Ok(()))
                    .map(|_| ());
            if let Some(lock) = lock {
                let _ = lock.unlock();
            }
            result
        })
        .await
        .map_err(io::Error::other)?
    }
    /// The rewrite itself, with the rewrite lock and (when `append_locked`) the append lock already held: edits every
    /// line and renames the result into place. Returns what the file held before (`None`: it did not exist) and what
    /// was written, for a rewind that may have to put it back (P146). A failure leaves the file as it was: when the rename landed but a
    /// later step failed (the directory sync), the previous content is written back, and the error says when even that
    /// failed. `before_write` sees what the file holds and what is about to replace it, and runs before anything is
    /// replaced; an error from it leaves the file as it was (P164: the rewind's journal and durable copy).
    fn rewrite_rewind_points_locked(
        w: &fuigo_session_writer::SessionWriter,
        path: &Path,
        append_locked: bool,
        edit: impl FnOnce(
            Vec<fuigo_workspace::session::file_state::RewindPointsLine>,
        ) -> Vec<fuigo_workspace::session::file_state::RewindPointsLine>,
        before_write: impl FnOnce(Option<&[u8]>, &[u8]) -> io::Result<()>,
    ) -> io::Result<(Option<Vec<u8>>, Vec<u8>)> {
        let previous = match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let lines = if append_locked {
            fuigo_workspace::session::file_state::read_rewind_points_lines_holding_append_lock(
                path,
            )?
        } else {
            fuigo_workspace::session::file_state::read_rewind_points_lines(path)?
        };
        let bytes = fuigo_workspace::session::file_state::encode_rewind_points_lines(&edit(lines))
            .map_err(io::Error::other)?;
        before_write(previous.as_deref(), &bytes)?;
        if let Err(error) = super::write_bytes_atomic_as(w, path, &bytes) {
            return Err(
                match Self::put_back_rewind_points(w, path, previous.as_deref()) {
                    Ok(()) => error,
                    Err(put_back) => io::Error::new(
                        error.kind(),
                        format!(
                            "{error}; rewind_points.jsonl was replaced and could not be put back ({put_back})"
                        ),
                    ),
                },
            );
        }
        Ok((previous, bytes))
    }
    /// Make `path` hold `previous` again (`None`: remove it) when it no longer does.
    fn put_back_rewind_points(
        w: &fuigo_session_writer::SessionWriter,
        path: &Path,
        previous: Option<&[u8]>,
    ) -> io::Result<()> {
        let current = std::fs::read(path).ok();
        if current.as_deref() == previous {
            return Ok(());
        }
        let outcome = match previous {
            Some(bytes) => super::write_bytes_atomic_as(w, path, bytes),
            None => w.remove_sync(w.rel_of(path)?),
        };
        if let Err(error) = &outcome {
            tracing::warn!(%error, path = %path.display(), "rewind_points.jsonl could not be put back after a failed rewrite");
        }
        outcome
    }
    /// The rewrite lock (`rewind_points.jsonl.rewrite.lock`, P140): EXCLUSIVE, taken by every rewriter of the rewind
    /// points BEFORE the shared append lock. Two rewriters hold the append lock shared at once, so without this one both
    /// read, edit and rename and the later rename drops the earlier edit (K19). Appenders and readers never take it.
    /// Bounded like the shared append lock the rewrite takes next (SHARED, `lock_bounded`, same deadline): `WouldBlock` after the deadline, `Ok(None)` when the lock
    /// file cannot be opened or locked.
    fn lock_rewrite_bounded(
        path: &Path,
        deadline: std::time::Instant,
    ) -> io::Result<Option<HeldLock>> {
        Self::lock_bounded(
            path,
            path.with_extension("jsonl.rewrite.lock"),
            false,
            deadline,
        )
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "lock sidecar (§5.6): .jsonl.lock / .jsonl.rewrite.lock / usage.json.lock"
    )]
    fn lock_bounded(
        path: &Path,
        lock_path: PathBuf,
        shared: bool,
        deadline: std::time::Instant,
    ) -> io::Result<Option<HeldLock>> {
        let lock = match super::owner_only::open(
            // F5-A: lock sidecar (§5.6): .jsonl.lock / .jsonl.rewrite.lock / usage.json.lock
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false), // F5-A: lock sidecar (§5.6): .jsonl.lock / .jsonl.rewrite.lock / usage.json.lock
            &lock_path,
        ) {
            Ok(lock) => lock,
            Err(error) => {
                tracing::debug!(%error, path = %lock_path.display(), "rewrite without a lock: it cannot be opened");
                return Ok(None);
            }
        };
        let lock = lock.into();
        match Self::take_lock_bounded(&lock, path, shared, deadline, || {
            #[cfg(test)]
            if !shared {
                REWRITE_LOCK_CONTENDED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            false
        }) {
            Ok(()) => Ok(Some(HeldLock::new(lock))),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Err(error),
            Err(error) => {
                tracing::debug!(%error, path = %lock_path.display(), "rewrite without a lock: it cannot be taken");
                Ok(None)
            }
        }
    }

    fn take_lock_bounded(
        lock: &fuigo_session_writer::SessionLock,
        path: &Path,
        shared: bool,
        deadline: std::time::Instant,
        stopped: impl Fn() -> bool,
    ) -> io::Result<()> {
        loop {
            let taken = if shared {
                lock.try_lock_shared()
            } else {
                lock.try_lock_exclusive()
            };
            match taken {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == fs2::lock_contended_error().kind() => {
                    if stopped() || std::time::Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            format!(
                                "{} is being written by another Fuigo process; it was not rewritten",
                                path.display()
                            ),
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        }
    }
    /// The rewind points of `path` that parse, in file order, and the line numbers of the rows that do not. A damaged row
    /// (a torn append the next append terminated) is neither dropped from the file nor allowed to fail the read: the full
    /// loads tolerate it the way rewind does (P123, P114 open item). Waits at most a few seconds for an append in progress
    /// (see `read_rewind_points_lines`), so it runs on a blocking thread.
    async fn read_rewind_points_tolerant(
        &self,
        path: PathBuf,
    ) -> io::Result<(Vec<RewindPoint>, Vec<usize>)> {
        tokio::task::spawn_blocking(move || {
            let lines = fuigo_workspace::session::file_state::read_rewind_points_lines(&path)?;
            let mut points = Vec::new();
            let mut damaged = Vec::new();
            for line in lines {
                match line {
                    fuigo_workspace::session::file_state::RewindPointsLine::Point(point) => {
                        points.push(point)
                    }
                    fuigo_workspace::session::file_state::RewindPointsLine::Damaged {
                        line,
                        ..
                    } => damaged.push(line),
                }
            }
            Ok((points, damaged))
        })
        .await
        .map_err(io::Error::other)?
    }
    /// Append a session update to the updates.jsonl file, wrapping it in an envelope with timestamp.
    pub(super) async fn append_update_to_file(
        &self,
        w: fuigo_session_writer::SessionWriter,
        path: PathBuf,
        update: &super::SessionUpdate,
        durability: AppendDurability,
    ) -> Result<(), super::AppendUpdateError> {
        #[cfg(test)]
        if let Some(append_probe) = &self.update_append_probe {
            append_probe(durability).map_err(super::AppendUpdateError::NotCommitted)?;
        }
        let envelope = SessionUpdateEnvelope::from_update(update).map_err(|e| {
            super::AppendUpdateError::NotCommitted(io::Error::new(io::ErrorKind::InvalidData, e))
        })?;
        let mut line = serde_json::to_vec(&envelope).map_err(|e| {
            super::AppendUpdateError::NotCommitted(io::Error::new(io::ErrorKind::InvalidData, e))
        })?;
        line.push(b'\n');
        #[cfg(test)]
        let file_sync_probe = self.file_sync_probe.clone();
        tokio::task::spawn_blocking(move || {
            Self::append_jsonl_line_sync_with(
                &w,
                &path,
                line,
                durability,
                |file| {
                    #[cfg(test)]
                    if let Some(probe) = &file_sync_probe {
                        probe()?;
                    }
                    Self::sync_file_durable(file)
                },
                || Self::sync_parent_directory(&path),
            )
            .map_err(AppendLineError::into_update_error)
        })
        .await
        .map_err(|error| super::AppendUpdateError::NotCommitted(io::Error::other(error)))?
    }
    async fn append_update_with_bookkeeping(
        &self,
        info: &Info,
        update: &super::SessionUpdate,
        durability: AppendDurability,
    ) -> Result<(), super::AppendUpdateError> {
        let w = self
            .owner(info)
            .map_err(super::AppendUpdateError::NotCommitted)?;
        self.append_update_to_file(w.clone(), self.updates_file(info), update, durability)
            .await?;
        if matches!(durability, AppendDurability::Durable) {
            // A durable update is a turn boundary (turn completed, activation): flush the chat history it describes
            // with it, one flush per boundary and none per message, so a power loss cannot leave a durable boundary over
            // chat lines that never reached the disk. Best effort: the update itself is committed.
            if let Err(error) = Self::sync_file_path_durable(w, self.chat_file(info)).await
                && error.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "could not flush chat_history.jsonl at a turn boundary");
            }
        }
        // F2: a buffered update's counters wait for the turn boundary; the durable one writes them all.
        if matches!(durability, AppendDurability::Buffered)
            && summary_defer::defer(&self.session_dir(info), 1, 0)
        {
            return Ok(());
        }
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                record_activity: true,
                messages: Some(super::summary_write::CounterOp::Increment(1)),
                ..Default::default()
            },
        )
        .await
        .map_err(super::AppendUpdateError::Committed)
    }
    /// Read session updates from an updates.jsonl file, handling both envelope and legacy formats.
    ///
    /// The borrowing envelope and `&RawValue` avoid an intermediate `Value` allocation.
    ///
    /// Corruption-tolerant like [`Self::read_chat_history_sync`]: a torn line (crashed or racing append) is skipped with a warning.
    /// Updates are display/replay data appended non-atomically, so skipping beats failing the session load.
    /// The live replay and fork-copy paths are equally lenient.
    fn read_updates_jsonl(&self, path: PathBuf) -> io::Result<Vec<super::SessionUpdate>> {
        if !path.exists() {
            return Ok(Vec::new());
        }
        let contents = std::fs::read(&path)?;
        let mut skipped_lines: usize = 0;
        let mut updates = Vec::new();
        for line in contents.split(|b| *b == b'\n') {
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            let parsed = std::str::from_utf8(line)
                .map_err(|e| e.to_string())
                .and_then(|s| SessionUpdateEnvelope::from_str(s).map_err(|e| e.to_string()));
            match parsed {
                Ok(update) => updates.push(update),
                Err(error) => {
                    skipped_lines += 1;
                    if skipped_lines == 1 {
                        tracing::warn!(
                            error = %error,
                            path = %path.display(),
                            "skipping unparseable updates.jsonl line (torn append?)"
                        );
                    }
                }
            }
        }
        if skipped_lines > 0 {
            tracing::warn!(
                skipped = skipped_lines,
                loaded = updates.len(),
                path = %path.display(),
                "skipped unparseable session update lines"
            );
        }
        Ok(updates)
    }
    /// A first `summary.json` create that renamed then failed its parent-dir sync leaves the file in place.
    /// Retrying `init_session` would otherwise load it as an existing session and never re-run that sync.
    /// Occupied dirs (chat/updates) already paid later parent syncs; skip them so a normal resume does not fsync (network home / macOS F_FULLFSYNC).
    fn sync_parent_if_first_create_summary(
        &self,
        info: &Info,
        summary_path: &Path,
    ) -> io::Result<()> {
        let lock_name = format!("{}.lock", super::SUMMARY_FILE);
        let only_first_create = std::fs::read_dir(self.session_dir(info))
            .map(|entries| {
                entries.flatten().all(|entry| {
                    matches!(
                        entry.file_name().to_str(),
                        Some(name) if name == super::SUMMARY_FILE
                            || name == lock_name
                            || name == fuigo_session_writer::lock::SESSION_WRITER_LOCK_FILE
                            || fuigo_session_writer::LOCK_SIDECARS.contains(&name)
                    )
                })
            })
            .unwrap_or(false);
        if !only_first_create {
            return Ok(());
        }
        #[cfg(test)]
        if let Some(probe) = &self.parent_sync_probe {
            probe()?;
        }
        super::sync_parent_dir_durable(summary_path)
    }
    /// A plain `std::fs::write` truncates before writing, so a concurrent reader may see an empty file.
    /// Writing a temp file then renaming avoids this.
    fn write_summary_sync(&self, info: &Info, summary: &Summary) -> io::Result<()> {
        let summary_path = self.summary_file(info);
        let bytes = serde_json::to_vec_pretty(summary)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as(&self.owner(info)?, &summary_path, &bytes)
    }
    pub(crate) fn read_summary_sync(&self, info: &Info) -> io::Result<Summary> {
        let path = self.summary_file(info);
        let bytes = std::fs::read(&path)?;
        if bytes.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("summary.json is empty (0 bytes): {}", path.display()),
            ));
        }
        let mut summary = match crate::session::persistence::rebuilt_if_withheld(&bytes, info) {
            Some(summary) => summary,
            None => serde_json::from_slice::<Summary>(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        };
        summary_defer::overlay(&self.session_dir(info), &mut summary);
        Ok(summary)
    }
    fn read_optional_json_sync<T: serde::de::DeserializeOwned>(
        &self,
        path: &Path,
    ) -> io::Result<Option<T>> {
        if !path.exists() {
            return Ok(None);
        }
        match std::fs::read_to_string(path) {
            Ok(s) if s.trim().is_empty() => Ok(None),
            // S2: a store the at-rest layer withheld is absent, not corrupt.
            Ok(s) if fuigo_secrets::at_rest::is_withheld(s.as_bytes()) => Ok(None),
            Ok(s) => match serde_json::from_str::<T>(&s) {
                Ok(v) => Ok(Some(v)),
                Err(e) => {
                    tracing::warn!(?e, "failed parsing json; returning None");
                    Ok(None)
                }
            },
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(?e, "failed reading json; returning None");
                }
                Ok(None)
            }
        }
    }
    fn load_workflow_runs_sync(
        &self,
        info: &Info,
    ) -> io::Result<Vec<crate::session::workflow::store::RestoredWorkflowRun>> {
        use crate::session::workflow::store::{
            MAX_RESTORED_WORKFLOW_RUNS, MAX_WORKFLOW_ARGS_BYTES, MAX_WORKFLOW_MANIFEST_BYTES,
            read_bounded_nofollow,
        };
        let workflows_dir = self.workflows_dir(info);
        match std::fs::symlink_metadata(&workflows_dir) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Ok(Vec::new());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Vec::new());
            }
            Err(error) => return Err(error),
        };
        // Only real, uncleared run folders count towards the cap. symlink_metadata never reports a link as a dir or file.
        let mut run_dirs: Vec<_> = std::fs::read_dir(&workflows_dir)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|run_dir| {
                std::fs::symlink_metadata(run_dir).is_ok_and(|meta| meta.is_dir())
                    && !std::fs::symlink_metadata(run_dir.join("cleared"))
                        .is_ok_and(|meta| meta.is_file())
            })
            .collect();
        run_dirs.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
        let truncated = run_dirs.len() > MAX_RESTORED_WORKFLOW_RUNS;
        run_dirs.truncate(MAX_RESTORED_WORKFLOW_RUNS);
        // Callers get the kept runs in ascending name order.
        run_dirs.reverse();
        if truncated {
            tracing::warn!(
                path = %workflows_dir.display(),
                limit = MAX_RESTORED_WORKFLOW_RUNS,
                "workflow restore run-count cap reached; ignoring remaining entries"
            );
        }
        let mut restored = Vec::new();
        for run_dir in run_dirs {
            let manifest_path = run_dir.join("state.json");
            let manifest = match read_bounded_nofollow(&manifest_path, MAX_WORKFLOW_MANIFEST_BYTES)
                .and_then(|bytes| {
                    serde_json::from_slice::<crate::session::workflow::store::WorkflowRunManifest>(
                        &bytes,
                    )
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
                }) {
                Ok(manifest) => manifest,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    tracing::warn!(path = %manifest_path.display(), %error, "skipping invalid workflow manifest");
                    continue;
                }
            };
            if !matches!(
                manifest.version,
                1..=crate::session::workflow::store::WORKFLOW_RUN_MANIFEST_VERSION
            ) || crate::session::workflow::store::validate_run_id(&manifest.state.run_id)
                .is_err()
                || run_dir.file_name().and_then(|name| name.to_str())
                    != Some(manifest.state.run_id.as_str())
            {
                tracing::warn!(path = %manifest_path.display(), "skipping unsupported or mismatched workflow manifest");
                continue;
            }
            let script_path = crate::session::workflow::store::script_revision_path(
                &run_dir,
                manifest.script_revision,
            );
            let script = match read_bounded_nofollow(
                &script_path,
                crate::session::workflow::registry::MAX_WORKFLOW_SOURCE_BYTES,
            )
            .and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
            }) {
                Ok(script) => script,
                Err(error) => {
                    tracing::warn!(path = %script_path.display(), %error, "skipping workflow with missing immutable script");
                    continue;
                }
            };
            let args_path = run_dir.join("args.json");
            let args = match read_bounded_nofollow(&args_path, MAX_WORKFLOW_ARGS_BYTES).and_then(
                |bytes| {
                    serde_json::from_slice(&bytes)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
                },
            ) {
                Ok(args) => args,
                Err(error) => {
                    tracing::warn!(path = %args_path.display(), %error, "skipping workflow with missing immutable args");
                    continue;
                }
            };
            let effort_path = run_dir.join("effort");
            let effort = match read_bounded_nofollow(
                &effort_path,
                crate::session::workflow::store::MAX_WORKFLOW_EFFORT_BYTES,
            ) {
                Ok(bytes) => {
                    match String::from_utf8(bytes)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
                        .and_then(|effort| {
                            let parsed = effort
                                .parse::<fuigo_sampling_types::ReasoningEffort>()
                                .map_err(|error| {
                                    io::Error::new(io::ErrorKind::InvalidData, error)
                                })?;
                            if effort != parsed.as_str() {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "workflow effort is not canonical",
                                ));
                            }
                            Ok(parsed)
                        }) {
                        Ok(effort) => Some(effort),
                        Err(error) => {
                            tracing::warn!(path = %effort_path.display(), %error, "skipping workflow with invalid immutable effort");
                            continue;
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    tracing::warn!(path = %effort_path.display(), %error, "skipping workflow with invalid immutable effort");
                    continue;
                }
            };
            restored.push(crate::session::workflow::store::RestoredWorkflowRun {
                manifest,
                script,
                args,
                effort,
            });
        }
        Ok(restored)
    }
    /// Read chat history from JSONL file, handling both legacy ChatRequestMessage format (version 0) and new ConversationItem format (version >= 1).
    ///
    /// Uses line-by-line format detection with fallback to handle mixed-format files that occur when continuing an old session with a newer binary.
    ///
    /// ## Corruption tolerance (torn / interleaved appends)
    ///
    /// Appends to `chat_history.jsonl` are not crash-atomic.
    /// A process kill mid-append (auto-update leader relaunch), `ENOSPC`, or two racing writers can leave a torn or merged line.
    /// (A second persistence actor on reconnect is one such racing writer.)
    /// The classic symptom is a serde error like ``expected `,` or `}` at line 1 column 571``.
    /// Failing the whole load on one bad line bricks the session forever ("Couldn't load session: FS_OTHER").
    /// Unparseable / undecodable lines are therefore *skipped* with a warning.
    /// The first time corruption is detected, the raw file is preserved as `chat_history.jsonl.corrupt` next to the original.
    /// The post-load snapshot rewrite (`persist_chat_history_jsonl_sync`) scrubs the bad lines from the live file.
    /// That leaves the quarantine copy as the only surviving evidence for debugging / manual recovery.
    ///
    /// Lines are split on raw `\n` bytes and parsed with `from_slice`.
    /// A write torn mid-UTF-8-codepoint therefore poisons only its own line, not a whole-file `read_to_string`.
    ///
    /// ## Legacy reasoning reconstruction (in-memory upgrade)
    ///
    /// Older sessions stored reasoning inline on the assistant (`AssistantItem.reasoning`).
    /// Early backend-search sessions stored it as `AssistantItem.raw_output: Vec<Value>`.
    /// Newer sessions don't have those fields on `AssistantItem` so serde would silently drop them.
    /// We pre-extract them via [`fuigo_sampling_types::upgrade_legacy_reasoning`].
    /// The sibling `Reasoning` / `BackendToolCall` items are emitted *before* the corresponding assistant.
    /// That matches the order `response_to_conversation_items` would produce.
    /// The file on disk is not rewritten; this is a load-time-only transform so resumed sessions get sibling-shape replay without disk-write risk.
    /// Idempotent: newer sessions have no `reasoning` / `raw_output` / `reasoning_content` fields, so the upgrader produces no siblings.
    /// The upgrader runs only for lines that decode successfully.
    /// A skipped corrupt line therefore never emits orphaned siblings or pollutes the sibling-dedup set.
    fn read_chat_history_with(
        &self,
        path: PathBuf,
        chat_format_version: u8,
        repair: Option<&fuigo_session_writer::SessionWriter>,
    ) -> io::Result<Vec<ConversationItem>> {
        self.read_chat_history_counting_with(path, chat_format_version, repair)
            .map(|(items, _skipped_lines)| items)
    }
    /// Tests: [`Self::read_chat_history_with`] as an unowned reader of a folder nobody holds (a fresh claim of it).
    #[cfg(test)]
    fn read_chat_history_sync(
        &self,
        path: PathBuf,
        chat_format_version: u8,
    ) -> io::Result<Vec<ConversationItem>> {
        let repair = test_repair_writer(&path);
        self.read_chat_history_with(path, chat_format_version, repair.as_ref())
    }
    #[cfg(test)]
    fn read_chat_history_counting_sync(
        &self,
        path: PathBuf,
        chat_format_version: u8,
    ) -> io::Result<(Vec<ConversationItem>, usize)> {
        let repair = test_repair_writer(&path);
        self.read_chat_history_counting_with(path, chat_format_version, repair.as_ref())
    }
    /// [`Self::read_chat_history_sync`], also returning how many lines were skipped as unparseable.
    /// The resume path uses the count, and the `.corrupt` copy made below, to decide whether the history needs
    /// [`load_repair`].
    fn read_chat_history_counting_with(
        &self,
        path: PathBuf,
        chat_format_version: u8,
        repair: Option<&fuigo_session_writer::SessionWriter>,
    ) -> io::Result<(Vec<ConversationItem>, usize)> {
        if !path.exists() {
            return Ok((Vec::new(), 0));
        }
        let contents = std::fs::read(&path)?;
        self.read_chat_history_counting_from_bytes(&path, &contents, chat_format_version, repair)
    }
    /// [`Self::read_chat_history_counting_sync`] on bytes the caller already read from `path` (the quarantine copy, when
    /// one is needed, is still made from the file). A fork copy reads the source once, under its append locks, and parses
    /// those bytes (P123).
    ///
    /// `repair`: the writer the `.corrupt` copy is made through (design F5 §5.7); `None` reads only.
    fn read_chat_history_counting_from_bytes(
        &self,
        path: &Path,
        contents: &[u8],
        chat_format_version: u8,
        repair: Option<&fuigo_session_writer::SessionWriter>,
    ) -> io::Result<(Vec<ConversationItem>, usize)> {
        let mut sibling_btc_ids_seen: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let mut upgraded_reasoning_count: usize = 0;
        let mut upgraded_btc_count: usize = 0;
        let mut skipped_lines: usize = 0;
        let mut first_skipped: Option<(usize, String)> = None;
        let mut skip_line = |line_no: usize, error: String| {
            skipped_lines += 1;
            if first_skipped.is_none() {
                first_skipped = Some((line_no, error));
            }
        };
        let mut items = Vec::new();
        for (line_idx, line) in contents.split(|b| *b == b'\n').enumerate() {
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            // S2: a record the at-rest layer withheld is a known placeholder, not corruption: it is
            // dropped without a skipped-line report or a quarantine copy.
            if line == fuigo_secrets::at_rest::WITHHELD_MARKER.as_bytes() || line == b"{}" {
                tracing::debug!(
                    line = line_idx + 1,
                    "chat history record withheld at rest; skipped"
                );
                continue;
            }
            let raw: serde_json::Value = match serde_json::from_slice(line) {
                Ok(raw) => raw,
                Err(e) => {
                    skip_line(line_idx + 1, e.to_string());
                    continue;
                }
            };
            let item_result = if chat_format_version >= CHAT_FORMAT_VERSION {
                serde_json::from_value::<ConversationItem>(raw.clone()).or_else(|e| {
                    serde_json::from_value::<ChatRequestMessage>(raw.clone())
                        .map(ConversationItem::from)
                        .map_err(|_| e)
                })
            } else {
                serde_json::from_value::<ChatRequestMessage>(raw.clone())
                    .map(ConversationItem::from)
                    .or_else(|e| {
                        serde_json::from_value::<ConversationItem>(raw.clone()).map_err(|_| e)
                    })
            };
            let item = match item_result {
                Ok(item) => item,
                Err(e) => {
                    skip_line(line_idx + 1, e.to_string());
                    continue;
                }
            };
            let siblings =
                fuigo_sampling_types::upgrade_legacy_reasoning(&raw, &mut sibling_btc_ids_seen);
            for sib in siblings {
                match &sib {
                    ConversationItem::Reasoning(_) => upgraded_reasoning_count += 1,
                    ConversationItem::BackendToolCall(_) => upgraded_btc_count += 1,
                    _ => {}
                }
                items.push(sib);
            }
            if let ConversationItem::BackendToolCall(b) = &item {
                sibling_btc_ids_seen.insert(b.id().to_string());
            }
            items.push(item);
        }
        let stripped = strip_invalid_images(&mut items);
        if first_skipped.is_some() || stripped > 0 {
            let quarantine = path.with_extension("jsonl.corrupt");
            if !quarantine.exists()
                && let Some(writer) = repair
                && let Some(rel) = quarantine.file_name()
                && let Err(e) = writer.copy_in_sync(path, rel)
            {
                tracing::warn!(
                    error = %e,
                    path = %quarantine.display(),
                    "failed to write chat history quarantine copy"
                );
            }
        }
        if let Some((first_line, first_error)) = first_skipped {
            tracing::warn!(
                skipped = skipped_lines,
                loaded = items.len(),
                first_line,
                first_error = %first_error,
                path = %path.display(),
                "skipped unparseable chat history lines (torn or interleaved \
                 append — crashed mid-write or concurrent writer?); loading \
                 the session without them, original preserved as *.corrupt"
            );
        }
        if stripped > 0 {
            tracing::warn!(
                count = stripped,
                path = %path.display(),
                "stripped invalid images from loaded chat history, original \
                 preserved as *.corrupt"
            );
        }
        if upgraded_reasoning_count > 0 || upgraded_btc_count > 0 {
            tracing::info!(
                upgraded_reasoning = upgraded_reasoning_count,
                upgraded_backend_tool_calls = upgraded_btc_count,
                "reconstructed legacy reasoning siblings from pre-sibling-split session"
            );
        }
        Ok((items, skipped_lines))
    }
    /// Queue a model pin for a session that has no summary yet; the first summary write after it appears lands it.
    pub(crate) fn hold_model_pin(&self, info: &Info, pinned: bool) {
        summary_defer::hold_pin(&self.session_dir(info), pinned);
    }
    /// Queue the session's switch origin the same way as [`Self::hold_model_pin`].
    pub(crate) fn hold_auto_window(&self, info: &Info, auto: bool) {
        summary_defer::hold_auto_window(&self.session_dir(info), auto);
    }
    /// Apply a typed [`SummaryPatch`](super::summary_write::SummaryPatch) to this session's `summary.json` under an exclusive sidecar lock.
    /// The read-modify-write thus serializes against every other writer (including a second persistence actor on reconnect, or another process).
    /// This is the only path live sessions use to mutate the summary.
    pub(crate) async fn apply_summary_patch(
        &self,
        info: &Info,
        patch: super::summary_write::SummaryPatch,
    ) -> io::Result<()> {
        self.apply_summary_patch_reporting(info, patch).await?;
        Ok(())
    }
    /// Like [`Self::apply_summary_patch`], but returns whether a `generated_title_if_absent` was applied or a manual pin was cleared.
    /// (`reset_title_to_auto` clears the pin; see [`Summary::apply_patch`].)
    async fn apply_summary_patch_reporting(
        &self,
        info: &Info,
        patch: super::summary_write::SummaryPatch,
    ) -> io::Result<bool> {
        // Review r1 H4: the RMW is the session writer's work. A resident session's goes through its live writer; a
        // dormant one's through a writer claimed here and held (moved into the blocking task) until the RMW is done.
        let writer = self.summary_writer(info).await?;
        let mut patch = patch;
        let dir = self.session_dir(info);
        let taken = summary_defer::take_into(&dir, &mut patch);
        let result = tokio::task::spawn_blocking(move || {
            super::summary_write::apply_patch_locked(&writer, &patch)
        })
        .await
        .map_err(io::Error::other)
        .and_then(|result| result);
        if result.is_err() {
            summary_defer::restore(&dir, taken);
        }
        result
    }
    /// The writer a listing's best-effort worktree heal runs as: this adapter's own, else the live writer of the session
    /// open in this process, else one claimed without waiting (`try_claim_reader`: a contended OS lock is not retried).
    /// `None` when the session is held elsewhere or still closing: the heal is skipped and a later listing retries it.
    /// A listing never blocks or fails on this.
    fn listing_heal_writer(
        &self,
        info: &Info,
        session_dir: &Path,
    ) -> Option<fuigo_session_writer::SessionWriter> {
        if let Some(writer) = self.held_writer(info)
            && writer.dir() == session_dir
        {
            return Some(writer);
        }
        let id = info.id.to_string();
        if let Some(writer) = fuigo_session_writer::SessionWriter::resident(&id)
            && writer.dir() == session_dir
        {
            return Some(writer);
        }
        match fuigo_session_writer::SessionWriter::try_claim_reader(id, session_dir) {
            Ok(writer) => Some(writer),
            Err(_busy) => {
                tracing::debug!(
                    "session {} is held by another writer; not healing its summary now",
                    info.id.0
                );
                None
            }
        }
    }
    /// The writer a summary patch runs as: this adapter's own, else the live writer of the session open in this process
    /// (`SessionWriter::resident`), else one claimed for the patch (waiting a short while for a previous writer of the
    /// id here to finish). A session another process holds is refused (`HeldElsewhere`) and nothing is written.
    async fn summary_writer(&self, info: &Info) -> io::Result<fuigo_session_writer::SessionWriter> {
        if let Some(writer) = self.held_writer(info) {
            return Ok(writer);
        }
        let dir = self.session_dir(info);
        let id = info.id.to_string();
        if let Some(writer) = fuigo_session_writer::SessionWriter::resident(&id)
            && writer.dir() == dir
        {
            return Ok(writer);
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        fuigo_session_writer::SessionWriter::claim(id, dir, deadline)
            .await
            .map_err(|error| match error {
                fuigo_session_writer::ClaimError::HeldElsewhere => {
                    io::Error::other(fuigo_session_writer::Refusal::HeldElsewhere)
                }
                fuigo_session_writer::ClaimError::StillClosing => io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "the session is still closing in this window; try again",
                ),
            })
    }
    /// `replace_chat_history` on the calling (blocking) thread, without the rewrite gate: the caller has just made
    /// the `.pre-repair` backup. For the load-time repair, which must hold the session lock until this I/O is done.
    /// [`StorageAdapter::replace_chat_history`] through the session's writer (design F5 §5.5: the on-disk repair claims
    /// the session and writes as that writer). The P96 rewrite gate applies as on the by-path rewrite.
    pub(crate) fn replace_chat_history_through(
        &self,
        session_writer: &fuigo_session_writer::SessionWriter,
        info: &Info,
        messages: &[ConversationItem],
    ) -> io::Result<()> {
        load_repair::rewrite_gate_as(&self.chat_file(info), Some(session_writer))?;
        Self::replace_chat_history_after_backup_through(session_writer, messages)
    }
    /// The chat-history rewrite after the load repair's backup, through the session's writer (design F5 §5.7: the load repair
    /// is its owner's work).
    pub(super) fn replace_chat_history_after_backup_through(
        session_writer: &fuigo_session_writer::SessionWriter,
        messages: &[ConversationItem],
    ) -> io::Result<()> {
        super::replace_chat_history_through(session_writer, &super::to_jsonl_bytes(messages)?)?;
        super::summary_write::apply_patch_locked(
            session_writer,
            &chat_rewrite_summary_patch(messages),
        )
        .map(|_| ())
    }
}
/// The summary fields set by a full rewrite of `chat_history.jsonl`.
fn chat_rewrite_summary_patch(messages: &[ConversationItem]) -> super::summary_write::SummaryPatch {
    let cwd_switch_bookkeeping_generation = messages
        .iter()
        .filter_map(ConversationItem::working_directory_switch_generation)
        .max()
        .unwrap_or(0);
    super::summary_write::SummaryPatch {
        chat_messages: Some(super::summary_write::CounterOp::Set(messages.len())),
        chat_format_version: Some(CHAT_FORMAT_VERSION),
        cwd_switch_bookkeeping_generation: Some(cwd_switch_bookkeeping_generation),
        ..Default::default()
    }
}
fn transform_session_id_in_update(
    update: super::SessionUpdate,
    new_id: &acp::SessionId,
) -> super::SessionUpdate {
    match update {
        super::SessionUpdate::Acp(mut notification) => {
            notification.session_id = new_id.clone();
            super::SessionUpdate::Acp(notification)
        }
        super::SessionUpdate::Fuigo(mut notification) => {
            notification.session_id = new_id.clone();
            super::SessionUpdate::Fuigo(notification)
        }
    }
}
/// Next `segment_NNN` index in `compaction_dir`: one past the highest existing segment, or 0 when none exist.
/// Resume-safe: the index is derived from disk, not memory.
async fn next_compaction_segment_index(compaction_dir: &std::path::Path) -> u64 {
    let Ok(mut entries) = tokio::fs::read_dir(compaction_dir).await else {
        return 0;
    };
    let mut next = 0u64;
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Some(n) = entry
            .file_name()
            .to_str()
            .and_then(fuigo_compaction_transcript::parse_segment_index)
        {
            next = next.max(n + 1);
        }
    }
    next
}
/// Tests: a writer for the folder holding `path`, claimed under a fresh id (an unowned reader of a folder nobody holds).
#[cfg(test)]
fn test_repair_writer(path: &Path) -> Option<fuigo_session_writer::SessionWriter> {
    let dir = path.parent()?;
    fuigo_session_writer::SessionWriter::try_claim(uuid::Uuid::now_v7().to_string(), dir).ok()
}

/// A write of a session folder with no writer (F5-C4): refused, never done by path.
pub(crate) fn no_writer_error(dir: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!(
            "no session writer for {}: refusing to write the session folder by path",
            dir.display()
        ),
    )
}
#[cfg(test)]
thread_local! {
    static TEST_NO_WRITER_FALLBACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Tests that prove the refusal turn the test-only writer fallback off for their thread.
#[cfg(test)]
pub(crate) fn set_test_no_writer_fallback(on: bool) {
    TEST_NO_WRITER_FALLBACK.with(|cell| cell.set(on));
}
#[cfg(test)]
fn test_no_writer_fallback() -> bool {
    TEST_NO_WRITER_FALLBACK.with(std::cell::Cell::get)
}
impl JsonlStorageAdapter {
    pub(crate) async fn init_session_for(
        &self,
        info: &Info,
        model_id: acp::ModelId,
        workflow_child: Option<crate::session::persistence::WorkflowChild>,
        model_pinned: bool,
    ) -> io::Result<Summary> {
        use crate::session::persistence::{Activation, check_activation};
        self.create_session_dir_owner_only(info)?;
        let summary_path = self.summary_file(info);
        if Path::new(&summary_path).exists() {
            self.sync_parent_if_first_create_summary(info, &summary_path)?;
            tracing::info!("Loading existing session from JSONL");
            let bytes = tokio::fs::read(&summary_path).await?;
            let mut summary = serde_json::from_slice::<Summary>(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            check_activation(
                summary.workflow_child.as_ref(),
                Activation::Open(workflow_child.as_ref()),
            )?;
            if super::summary_write::worktree_repair_due(&summary).is_some() {
                // Review r2: the heal is the session writer's work; a session held elsewhere keeps its summary as read.
                let heal_writer = self.summary_writer(info).await.ok();
                summary = tokio::task::spawn_blocking(move || {
                    super::summary_write::repair_untagged_worktree_summary(&mut summary, |_| {
                        heal_writer
                    });
                    summary
                })
                .await
                .map_err(io::Error::other)?;
            }
            summary.workflow_child = workflow_child;
            Ok(summary)
        } else {
            tracing::info!("Creating new session in JSONL");
            let mut summary = Summary::new(info, model_id)?;
            summary.model_pinned = model_pinned;
            summary.workflow_child = workflow_child;
            summary.session_tool_policy = crate::session::tool_policy::ToolPolicy::Fresh;
            let (profile, explicit) = fuigo_sandbox::session_profile_stamp();
            summary.sandbox_profile = profile.map(String::from);
            summary.sandbox_profile_explicit = explicit;
            self.write_summary_sync(info, &summary)?;
            Ok(summary)
        }
    }
}

#[async_trait]
impl StorageAdapter for JsonlStorageAdapter {
    fn release_writer(&self) {
        self.release_writer_slot();
    }
    async fn flush_summary(&self, info: &Info) -> io::Result<()> {
        if !summary_defer::has_pending(&self.session_dir(info)) {
            return Ok(());
        }
        self.apply_summary_patch(info, super::summary_write::SummaryPatch::default())
            .await
    }
    fn session_writer(&self, info: &Info) -> io::Result<fuigo_session_writer::SessionWriter> {
        self.owner(info)
    }
    async fn init_session(&self, info: &Info, model_id: acp::ModelId) -> io::Result<Summary> {
        self.init_session_for(info, model_id, None, false).await
    }
    async fn update_session_title(&self, info: &Info, session_title: String) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                generated_title: Some(session_title),
                ..Default::default()
            },
        )
        .await
    }
    async fn set_session_kind_if_absent(&self, info: &Info, kind: String) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                session_kind_if_absent: Some(kind),
                ..Default::default()
            },
        )
        .await
    }
    async fn set_generated_title_if_absent(
        &self,
        info: &Info,
        session_title: String,
    ) -> io::Result<bool> {
        self.apply_summary_patch_reporting(
            info,
            super::summary_write::SummaryPatch {
                generated_title_if_absent: Some(session_title),
                ..Default::default()
            },
        )
        .await
    }
    async fn regenerate_generated_title(
        &self,
        info: &Info,
        session_title: String,
    ) -> io::Result<bool> {
        self.apply_summary_patch_reporting(
            info,
            super::summary_write::SummaryPatch {
                generated_title_regenerate: Some(session_title),
                ..Default::default()
            },
        )
        .await
    }
    async fn reset_title_to_auto(&self, info: &Info) -> io::Result<bool> {
        self.apply_summary_patch_reporting(
            info,
            super::summary_write::SummaryPatch {
                reset_title_to_auto: true,
                ..Default::default()
            },
        )
        .await
    }
    async fn set_last_recap(&self, info: &Info, recap: Option<String>) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                last_recap: Some(recap),
                ..Default::default()
            },
        )
        .await
    }
    async fn set_last_turn_summary(
        &self,
        info: &Info,
        summary: Option<(String, String)>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                last_turn_summary: Some(summary),
                ..Default::default()
            },
        )
        .await
    }
    async fn append_update(&self, info: &Info, update: &super::SessionUpdate) -> io::Result<()> {
        self.append_update_commit_aware(info, update)
            .await
            .map_err(super::AppendUpdateError::into_io_error)
    }
    async fn append_update_commit_aware(
        &self,
        info: &Info,
        update: &super::SessionUpdate,
    ) -> Result<(), super::AppendUpdateError> {
        self.append_update_with_bookkeeping(info, update, AppendDurability::Buffered)
            .await
    }
    async fn append_update_durable_commit_aware(
        &self,
        info: &Info,
        update: &super::SessionUpdate,
    ) -> Result<(), super::AppendUpdateError> {
        self.append_update_with_bookkeeping(info, update, AppendDurability::Durable)
            .await
    }
    async fn append_chat_message(&self, info: &Info, message: &ConversationItem) -> io::Result<()> {
        self.append_chat_message_commit_aware(info, message)
            .await
            .map_err(super::AppendChatError::into_io_error)
    }
    async fn append_chat_message_commit_aware(
        &self,
        info: &Info,
        message: &ConversationItem,
    ) -> Result<(), super::AppendChatError> {
        let w = self
            .owner(info)
            .map_err(super::AppendChatError::NotCommitted)?;
        self.append_jsonl(w, self.chat_file(info), message)
            .await
            .map_err(super::AppendChatError::NotCommitted)?;
        // F2: held until the turn boundary (see `summary_defer`).
        if summary_defer::defer(&self.session_dir(info), 0, 1) {
            return Ok(());
        }
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                record_activity: true,
                chat_messages: Some(super::summary_write::CounterOp::Increment(1)),
                chat_format_version: Some(CHAT_FORMAT_VERSION),
                ..Default::default()
            },
        )
        .await
        .map_err(super::AppendChatError::Committed)
    }
    async fn append_cwd_switch_commit_aware(
        &self,
        info: &Info,
        message: &ConversationItem,
    ) -> Result<StrictAppendAck, super::AppendCwdSwitchError> {
        self.append_cwd_switch_with_bookkeeping(info, message).await
    }
    async fn update_current_model_and_agent(
        &self,
        info: &Info,
        model_id: Option<&acp::ModelId>,
        agent_name: Option<&str>,
        reasoning_effort: Option<Option<fuigo_sampling_types::ReasoningEffort>>,
        context_window: Option<Option<std::num::NonZeroU64>>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                model: Some(super::summary_write::ModelPatch {
                    model_id: model_id.cloned(),
                    agent_name: agent_name.map(String::from),
                    reasoning_effort,
                    context_window,
                }),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_collection_id(&self, info: &Info, collection_id: &str) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                collection_id: Some(collection_id.to_string()),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_git_head(
        &self,
        info: &Info,
        commit: Option<String>,
        branch: Option<String>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                git_head: Some(super::summary_write::GitHeadPatch { commit, branch }),
                ..Default::default()
            },
        )
        .await
    }
    async fn update_next_trace_turn(
        &self,
        info: &Info,
        next_trace_turn: u64,
        request_id: Option<&str>,
    ) -> io::Result<()> {
        self.apply_summary_patch(
            info,
            super::summary_write::SummaryPatch {
                trace_turn: Some(super::summary_write::TraceTurnPatch {
                    next_trace_turn,
                    request_id: request_id.map(String::from),
                }),
                ..Default::default()
            },
        )
        .await
    }
    async fn write_plan_state(&self, info: &Info, state: &TodoState) -> io::Result<()> {
        let state_json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as_async(&self.owner(info)?, &self.plan_file(info), state_json)
            .await
    }
    async fn write_plan_mode_state(
        &self,
        info: &Info,
        state: &crate::session::plan_mode::PlanModeSnapshot,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as_async(
            &self.owner(info)?,
            &self.plan_mode_state_file(info),
            json,
        )
        .await
    }
    async fn write_signals(
        &self,
        info: &Info,
        signals: &crate::session::signals::SessionSignals,
    ) -> io::Result<()> {
        let signals_json = serde_json::to_vec(signals)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as_async(
            &self.owner(info)?,
            &self.signals_file(info),
            signals_json,
        )
        .await
    }
    async fn read_usage(
        &self,
        info: &Info,
    ) -> io::Result<Option<crate::session::usage_file::SessionUsageFile>> {
        let path = self.usage_file(info);
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if data.iter().all(u8::is_ascii_whitespace) || fuigo_secrets::at_rest::is_withheld(&data) {
            return Ok(None);
        }
        serde_json::from_slice(&data)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
    async fn update_usage(
        &self,
        info: &Info,
        switch: Option<std::sync::Arc<crate::agent::credential_scrub::SwitchControl>>,
        update: Box<
            dyn FnOnce(
                    Option<crate::session::usage_file::SessionUsageFile>,
                ) -> crate::session::usage_file::SessionUsageFile
                + Send,
        >,
    ) -> io::Result<(
        crate::session::usage_file::SessionUsageFile,
        Option<io::Error>,
    )> {
        let path = self.usage_file(info);
        let lock_path = path.with_file_name(format!("{}.lock", super::USAGE_FILE));
        let w = self.owner(info)?;
        tokio::task::spawn_blocking(move || {
            let lock = w.open_lock(w.rel_of(&lock_path)?)?;
            // Even a preceding turn's write can hold the persistence queue ahead of a switch.
            let deadline = std::time::Instant::now() + FILE_LOCK_WAIT;
            Self::take_lock_bounded(&lock, &path, false, deadline, || {
                switch
                    .as_ref()
                    .is_some_and(|control| control.check().is_err())
            })?;
            let result = (|| {
                let current = match std::fs::read(&path) {
                    Ok(data)
                        if data.iter().all(u8::is_ascii_whitespace)
                            || fuigo_secrets::at_rest::is_withheld(&data) =>
                    {
                        None
                    }
                    Ok(data) => Some(
                        serde_json::from_slice(&data)
                            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
                    ),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                };
                let mut updated = update(current);
                // F4: rows past the cap (a legacy file's too, on its first turn here) go to the archive first.
                let archived = updated.drain_overflow()?;
                if !archived.is_empty() {
                    w.append_line_checked_sync(
                        crate::session::usage_file::USAGE_ARCHIVE_FILE,
                        &archived,
                    )?;
                }
                let json = serde_json::to_vec_pretty(&updated)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                let warning = match super::write_bytes_atomic_reporting_as(&w, &path, &json) {
                    Ok(()) => None,
                    Err(super::AtomicWriteError::Replaced(error)) => Some(error),
                    Err(super::AtomicWriteError::NotReplaced(error)) => return Err(error),
                };
                Ok((updated, warning))
            })();
            let _ = lock.unlock();
            result
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn write_usage(
        &self,
        info: &Info,
        usage: &crate::session::usage_file::SessionUsageFile,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(usage)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as_async(&self.owner(info)?, &self.usage_file(info), json).await
    }
    async fn write_announcement_state(
        &self,
        info: &Info,
        state: &crate::session::announcement_state::AnnouncementState,
    ) -> io::Result<()> {
        let json =
            serde_json::to_vec(state).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as_async(
            &self.owner(info)?,
            &self.announcement_state_file(info),
            json,
        )
        .await
    }
    async fn write_goal_mode_state(
        &self,
        info: &Info,
        state: &crate::session::goal_tracker::GoalOrchestration,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let target = self.goal_mode_state_file(info);
        super::write_bytes_atomic_as_async(&self.owner(info)?, &target, json).await
    }
    async fn delete_goal_mode_state(&self, info: &Info) -> io::Result<()> {
        super::remove_file_as(&self.owner(info)?, &self.goal_mode_state_file(info))
    }
    async fn write_workflow_run_state(
        &self,
        info: &Info,
        manifest: &crate::session::workflow::store::WorkflowRunManifest,
    ) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(manifest)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let target = self.workflow_run_state_file(info, &manifest.state.run_id)?;
        let w = self.owner(info)?;
        if let Some(parent) = target.parent()
            && parent.join("cleared").is_file()
        {
            // Nothing is written for a cleared run; an acknowledged write (F1 §3.2 dispatch record) must not read it as durable.
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "workflow run was cleared; its state is not written",
            ));
        }
        if target.is_file()
            && let Ok(existing) = tokio::fs::read(&target).await
            && let Ok(on_disk) = serde_json::from_slice::<
                crate::session::workflow::store::WorkflowRunManifest,
            >(&existing)
            && on_disk.state.run_id == manifest.state.run_id
            && on_disk.state.revision > manifest.state.revision
        {
            tracing::debug!(
                run_id = %manifest.state.run_id,
                on_disk_revision = on_disk.state.revision,
                incoming_revision = manifest.state.revision,
                "skipping stale workflow manifest write"
            );
            return Ok(());
        }
        // The writer's atomic replace: an owner-only temporary sibling, synced, renamed over the manifest.
        super::write_bytes_atomic_as_async(&w, &target, json).await
    }
    async fn delete_workflow_run_state(&self, info: &Info, run_id: &str) -> io::Result<()> {
        let target = self.workflow_run_state_file(info, run_id)?;
        let w = self.owner(info)?;
        if let Some(parent) = target.parent() {
            let cleared = parent.join("cleared");
            if !cleared.exists() {
                super::write_bytes_atomic_as_async(&w, &cleared, Vec::new()).await?;
            }
        }
        super::remove_file_as(&w, &target)
    }
    async fn load_session(
        &self,
        info: &Info,
        access: super::Access<'_>,
    ) -> io::Result<PersistedData> {
        let summary = self.read_summary_sync(info)?;
        let chat_file = self.chat_file(info);
        let repair = access.repair_writer(&info.id.0, &self.session_dir(info));
        let repair = repair.as_deref();
        let chat_history =
            match self.ensure_chat_history(info, summary.chat_format_version, access, repair)? {
                Some(bytes) => {
                    self.read_chat_history_counting_from_bytes(
                        &chat_file,
                        &bytes,
                        summary.chat_format_version,
                        None,
                    )?
                    .0
                }
                None => {
                    self.read_chat_history_with(chat_file, summary.chat_format_version, repair)?
                }
            };
        let updates = self.read_updates_jsonl(self.updates_file(info))?;
        let plan_state = self.read_optional_json_sync::<TodoState>(&self.plan_file(info))?;
        let plan_mode_state = self
            .read_optional_json_sync::<crate::session::plan_mode::PlanModeSnapshot>(
                &self.plan_mode_state_file(info),
            )?;
        let signals = self.read_optional_json_sync::<crate::session::signals::SessionSignals>(
            &self.signals_file(info),
        )?;
        let announcement_state = self
            .read_optional_json_sync::<crate::session::announcement_state::AnnouncementState>(
                &self.announcement_state_file(info),
            )?;
        let goal_mode_state = self
            .read_optional_json_sync::<crate::session::goal_tracker::GoalOrchestration>(
                &self.goal_mode_state_file(info),
            )?;
        let workflow_runs = self.load_workflow_runs_sync(info)?;
        let (rewind_points, damaged_rewind_lines) = self
            .read_rewind_points_tolerant(self.rewind_points_file(info))
            .await?;
        if !damaged_rewind_lines.is_empty() {
            tracing::warn!(
                session_id = %info.id,
                lines = ?damaged_rewind_lines,
                "rewind_points.jsonl has damaged rows; they are kept in the file and left out of this load"
            );
        }
        let result = PersistedData {
            summary,
            chat_history,
            updates,
            plan_state,
            plan_mode_state,
            rewind_points,
            damaged_rewind_lines,
            signals,
            announcement_state,
            goal_mode_state,
            workflow_runs,
        };
        tracing::info!(
            session_id = %info.id,
            num_chat_messages = result.chat_history.len(),
            num_updates = result.updates.len(),
            has_plan = result.plan_state.is_some(),
            has_signals = result.signals.is_some(),
            num_rewind_points = result.rewind_points.len(),
            chat_format_version = result.summary.chat_format_version,
            "Session data loaded successfully from JSONL"
        );
        Ok(result)
    }
    /// Resume path: loads everything except updates and rewind points.
    /// Rewind points can be huge (full file-content snapshots) and are needed only on an actual rewind.
    /// So they're deferred and loaded lazily by `FileStateTracker`.
    async fn load_session_without_updates(
        &self,
        info: &Info,
        access: super::Access<'_>,
    ) -> io::Result<super::PersistedDataLight> {
        tracing::info!("Loading session data (without updates) from JSONL");
        let summary = self.read_summary_sync(info)?;
        let chat_file = self.chat_file(info);
        let repair = access.repair_writer(&info.id.0, &self.session_dir(info));
        let repair = repair.as_deref();
        let (mut chat_history, mut skipped_chat_lines) =
            match self.ensure_chat_history(info, summary.chat_format_version, access, repair)? {
                Some(bytes) => self.read_chat_history_counting_from_bytes(
                    &chat_file,
                    &bytes,
                    summary.chat_format_version,
                    None,
                )?,
                None => self.read_chat_history_counting_with(
                    chat_file,
                    summary.chat_format_version,
                    repair,
                )?,
            };
        // A compaction that committed while its rewrite of chat_history.jsonl never landed: the history is its
        // projection and the items written after it (P111, DI-03). Unreadable lines among those are counted like torn
        // lines, so the load-time repair (P96) sees them.
        if let Some(recovered) =
            compaction_witness::recover_unapplied_compaction(&self.session_dir(info))
        {
            chat_history = recovered.history;
            // The same repair the normal reader applies: an invalid image appended after the compaction must not
            // reject every request of the resumed run.
            strip_invalid_images(&mut chat_history);
            skipped_chat_lines = recovered.skipped_lines;
        }
        let plan_state = self.read_optional_json_sync::<TodoState>(&self.plan_file(info))?;
        let plan_mode_state = self
            .read_optional_json_sync::<crate::session::plan_mode::PlanModeSnapshot>(
                &self.plan_mode_state_file(info),
            )?;
        let signals = self.read_optional_json_sync::<crate::session::signals::SessionSignals>(
            &self.signals_file(info),
        )?;
        let announcement_state = self
            .read_optional_json_sync::<crate::session::announcement_state::AnnouncementState>(
                &self.announcement_state_file(info),
            )?;
        let goal_mode_state = self
            .read_optional_json_sync::<crate::session::goal_tracker::GoalOrchestration>(
                &self.goal_mode_state_file(info),
            )?;
        let workflow_runs = self.load_workflow_runs_sync(info)?;
        let result = super::PersistedDataLight {
            summary,
            chat_history,
            skipped_chat_lines,
            plan_state,
            plan_mode_state,
            signals,
            announcement_state,
            goal_mode_state,
            workflow_runs,
        };
        tracing::info!(
            session_id = %info.id,
            num_chat_messages = result.chat_history.len(),
            has_plan = result.plan_state.is_some(),
            has_signals = result.signals.is_some(),
            chat_format_version = result.summary.chat_format_version,
            "Session data loaded (without updates, rewind points deferred) from JSONL"
        );
        Ok(result)
    }
    async fn load_summary(&self, info: &Info) -> io::Result<Summary> {
        let info_clone = info.clone();
        let summary_handle = {
            let info = info_clone.clone();
            let adapter_clone = self.clone();
            tokio::task::spawn_blocking(move || {
                let adapter = adapter_clone;
                adapter.read_summary_sync(&info)
            })
        };
        let summary = summary_handle.await.map_err(io::Error::other)??;
        Ok(summary)
    }
    async fn list_sessions(&self, cwd: Option<&str>) -> io::Result<Vec<Summary>> {
        Ok(self.list_sessions_with_skipped(cwd).await?.0)
    }
    async fn delete_session(&self, info: &Info) -> io::Result<()> {
        // F5-C4: the wipe is the session writer's (design §6.3: rename while held, release, remove).
        self.owner(info)?.delete_tree().await
    }
    async fn append_rewind_point(&self, info: &Info, point: &RewindPoint) -> io::Result<()> {
        self.append_jsonl(self.owner(info)?, self.rewind_points_file(info), point)
            .await
    }
    async fn load_rewind_points(&self, info: &Info) -> io::Result<Vec<RewindPoint>> {
        let (points, damaged) = self
            .read_rewind_points_tolerant(self.rewind_points_file(info))
            .await?;
        if !damaged.is_empty() {
            tracing::warn!(
                session_id = %info.id,
                lines = ?damaged,
                "rewind_points.jsonl has damaged rows; they are kept in the file and left out of this load"
            );
        }
        Ok(points)
    }
    // Both rewrites keep the rows that do not parse (a torn append the next append terminated): failing on them left
    // the undone prompts' points on disk for the next resume, and dropping them would forget which prompts' saved
    // files are missing, which file rewinds must keep refusing (P114).
    async fn truncate_rewind_points_from(&self, info: &Info, from_index: usize) -> io::Result<()> {
        self.rewrite_rewind_points(info, move |lines| {
            fuigo_workspace::session::file_state::truncate_rewind_points_lines(lines, from_index)
        })
        .await
    }
    async fn merge_rewind_points_from(&self, info: &Info, target_index: usize) -> io::Result<()> {
        self.rewrite_rewind_points(info, move |lines| {
            fuigo_workspace::session::file_state::merge_rewind_points_lines(lines, target_index)
        })
        .await
    }
    async fn lock_rewind_points_rewrite(
        &self,
        info: &Info,
    ) -> io::Result<super::RewindPointsRewriteLock> {
        let path = self.rewind_points_file(info);
        tokio::task::spawn_blocking(move || {
            // The rewrite lock is kept by the rewind until it is done: no other rewriter can come between the rewind's
            // rewrite and a put-back (P146). The append lock is only probed, under the same deadline, so that an
            // append stuck in another process refuses the rewind now; holding it would stop this process's own
            // appends on the persistence queue the rewind waits on.
            let deadline = std::time::Instant::now() + rewrite_lock_wait();
            let rewrite = Self::lock_rewrite_bounded(&path, deadline)?;
            drop(Self::lock_bounded(
                &path,
                path.with_extension("jsonl.lock"),
                true,
                deadline,
            )?);
            Ok(super::RewindPointsRewriteLock { rewrite })
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn rewrite_rewind_points_holding(
        &self,
        info: &Info,
        rewrite: super::RewindPointsRewrite,
        rewound: Vec<fuigo_workspace::session::file_state::RewoundIdentity>,
        conversation: Option<super::RewindConversation>,
    ) -> io::Result<super::RewindPointsUndo> {
        let path = self.rewind_points_file(info);
        let chat_path = self.chat_file(info);
        let updates_path = self.updates_file(info);
        // F5-C4 gap f: the journal, the durable copy and the rewrite are the session writer's.
        let w = self.owner(info)?;
        tokio::task::spawn_blocking(move || -> io::Result<super::RewindPointsUndo> {
            // The caller holds the rewrite lock. Everything below runs under the append lock, so the durable copy, the
            // bytes kept for a put-back and the rewrite all see the same file.
            let deadline = std::time::Instant::now() + rewrite_lock_wait();
            let append =
                Self::lock_bounded(&path, path.with_extension("jsonl.lock"), true, deadline)?;
            let result = (|| {
                let copy = super::rewind_points_pre_rewind_copy(&path);
                let journal = super::rewind_points_journal(&path);
                // What the file holds now goes to a durable copy before it is replaced, so that a put-back that fails
                // (or a crash before the rewind is done) never loses it. A copy left by an earlier rewind refuses this
                // one before it starts (see the rewind handler), so none is overwritten here. The journal goes first
                // (P164): a copy is never on disk without the journal that says what the rewind was doing, except a
                // copy left by a Fuigo older than 1.0.22.
                let write_copy = |previous: Option<&[u8]>, written: &[u8]| -> io::Result<()> {
                    let Some(previous) = previous else {
                        return Ok(());
                    };
                    let entry = rewind_reconcile::RewindJournal::new(
                        rewrite,
                        &rewound,
                        previous,
                        written,
                        conversation,
                        &chat_path,
                        &updates_path,
                    )?;
                    super::write_bytes_atomic_as(&w, &journal, &entry.to_bytes()?)?;
                    super::write_bytes_atomic_as(&w, &copy, previous)
                };
                let (previous, written) = Self::rewrite_rewind_points_locked(
                    &w,
                    &path,
                    append.is_some(),
                    |lines| match rewrite {
                        super::RewindPointsRewrite::TruncateFrom(from_index) => {
                            fuigo_workspace::session::file_state::truncate_rewind_points_lines_with(
                                lines, from_index, &rewound,
                            )
                        }
                        super::RewindPointsRewrite::Identities(_) => {
                            fuigo_workspace::session::file_state::truncate_rewind_points_lines_with(
                                lines,
                                usize::MAX,
                                &rewound,
                            )
                        }
                        super::RewindPointsRewrite::MergeFrom(target_index) => {
                            fuigo_workspace::session::file_state::merge_rewind_points_lines(
                                lines,
                                target_index,
                            )
                        }
                    },
                    write_copy,
                )
                .inspect_err(|_| {
                    // The file is as it was (nothing changed, or it was put back), or the copy was never made: the
                    // copy and the journal are not needed. When the file is not as it was, both stay.
                    if copy.symlink_metadata().is_err()
                        || std::fs::read(&path).ok() == std::fs::read(&copy).ok()
                    {
                        let _ = super::remove_file_as(&w, &copy);
                        let _ = super::remove_file_as(&w, &journal);
                    }
                })?;
                Ok(super::RewindPointsUndo {
                    previous,
                    written,
                    rewound: rewound.clone(),
                })
            })();
            if let Some(append) = append {
                let _ = append.unlock();
            }
            result
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn end_rewind_points_rewrite(
        &self,
        info: &Info,
        undo: super::RewindPointsUndo,
        put_back: bool,
    ) -> io::Result<()> {
        let path = self.rewind_points_file(info);
        let w = self.owner(info)?;
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            // The caller still holds the rewrite lock: no other rewrite came in between. Appends may have: the
            // put-back keeps every row appended after the rewind's rewrite, behind what the file held before.
            if put_back {
                let deadline = std::time::Instant::now() + rewrite_lock_wait();
                let append = Self::lock_bounded(&path, path.with_extension("jsonl.lock"), true, deadline)?;
                let result = (|| {
                    let current = std::fs::read(&path)?;
                    let Some(appended) = current.strip_prefix(undo.written.as_slice()) else {
                        return Err(io::Error::other(
                            "rewind_points.jsonl was rewritten by another process since the rewind changed it",
                        ));
                    };
                    // The files the rewind wrote stay written, so the rows put back record what it left.
                    let mut restored = fuigo_workspace::session::file_state::note_rewound_in_bytes(
                        undo.previous.as_deref().unwrap_or_default(),
                        &undo.rewound,
                    );
                    // A last row the file held without its newline must not run into the first appended row.
                    if !appended.is_empty() && !restored.is_empty() && !restored.ends_with(b"\n") {
                        restored.push(b'\n');
                    }
                    restored.extend_from_slice(appended);
                    if undo.previous.is_none() && restored.is_empty() {
                        return Self::put_back_rewind_points(&w, &path, None);
                    }
                    super::write_bytes_atomic_as(&w, &path, &restored)
                })();
                if let Some(append) = append {
                    let _ = append.unlock();
                }
                result?;
            }
            // The rewind is done either way; the durable copy is not needed any more. When the put-back failed it
            // stays (the error above returned first), and the message names it. The journal goes after the copy, so a
            // copy is never left without it (P164).
            rewind_reconcile::remove_copy_then_journal(&w, &path)
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn sync_session_files_selected(
        &self,
        info: &Info,
        files: super::SessionFileSet,
    ) -> io::Result<()> {
        let info_clone = info.clone();
        let adapter_clone = self.clone();
        tokio::task::spawn_blocking(move || -> io::Result<()> {
            let adapter = adapter_clone;
            #[cfg(test)]
            if let Some(session_sync_probe) = &adapter.session_sync_probe {
                session_sync_probe(files)?;
            }
            let files_to_sync = [
                (files.updates, adapter.updates_file(&info_clone)),
                (files.chat, adapter.chat_file(&info_clone)),
                (files.summary, adapter.summary_file(&info_clone)),
                (files.plan, adapter.plan_file(&info_clone)),
                (files.rewind_points, adapter.rewind_points_file(&info_clone)),
            ];
            let writer = adapter.owner(&info_clone)?;
            for (selected, file_path) in &files_to_sync {
                if !selected {
                    continue;
                }
                match writer.sync_existing_sync(writer.rel_of(file_path)?) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            match super::sync_dir_durable(&adapter.session_dir(&info_clone)) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn backup_chat_history_before_strip(&self, info: &Info) -> io::Result<()> {
        let path = self.chat_file(info);
        let backup = path.with_extension("jsonl.pre-strip");
        if !tokio::fs::try_exists(&path).await? || tokio::fs::try_exists(&backup).await? {
            return Ok(());
        }
        let staging = path.with_extension("jsonl.pre-strip.tmp");
        let w = self.owner(info)?;
        let (staging_rel, backup_rel) = (
            w.rel_of(&staging)?.to_path_buf(),
            w.rel_of(&backup)?.to_path_buf(),
        );
        w.copy_in(path, staging_rel.clone()).await?;
        w.rename(staging_rel, backup_rel).await
    }
    async fn replace_chat_history(
        &self,
        info: &Info,
        messages: &[ConversationItem],
    ) -> io::Result<()> {
        let chat_file = self.chat_file(info);
        // A load-time repair that could not be backed up holds back every rewrite until the backup exists (P96).
        let w = self.owner(info)?;
        load_repair::rewrite_gate_as(&chat_file, Some(&w))?;
        self.write_jsonl(&w, chat_file, messages).await?;
        self.apply_summary_patch(info, chat_rewrite_summary_patch(messages))
            .await
    }
    async fn replace_chat_history_commit_aware(
        &self,
        info: &Info,
        messages: &[ConversationItem],
    ) -> Result<(), super::AppendChatError> {
        use super::AppendChatError::{Committed, NotCommitted};
        let chat_file = self.chat_file(info);
        let w = self.owner(info).map_err(NotCommitted)?;
        load_repair::rewrite_gate_as(&chat_file, Some(&w)).map_err(NotCommitted)?;
        let bytes = super::to_jsonl_bytes(messages).map_err(NotCommitted)?;
        // The writer says whether its rename over the file happened (a failed directory sync after it still leaves the
        // new history in place).
        match super::write_bytes_atomic_reporting_as_async(&w, &chat_file, bytes).await {
            Ok(()) => {}
            Err(super::AtomicWriteError::Replaced(error)) => return Err(Committed(error)),
            Err(super::AtomicWriteError::NotReplaced(error)) => return Err(NotCommitted(error)),
        }
        self.apply_summary_patch(info, chat_rewrite_summary_patch(messages))
            .await
            .map_err(Committed)
    }
    async fn copy_session_data(
        &self,
        source_info: &Info,
        target_info: &Info,
        options: super::CopySessionOptions,
    ) -> io::Result<super::CopySessionResult> {
        let storage = self.clone();
        let source = source_info.clone();
        let target = target_info.clone();
        tokio::task::spawn_blocking(move || {
            storage.copy_session_data_sync(&source, &target, options)
        })
        .await
        .map_err(|e| io::Error::other(format!("spawn_blocking panicked: {e}")))?
    }
    async fn copy_session_data_as(
        &self,
        source_info: &Info,
        target_info: &Info,
        options: super::CopySessionOptions,
        target: &fuigo_session_writer::SessionWriter,
    ) -> io::Result<super::CopySessionResult> {
        let storage = self.clone();
        let source = source_info.clone();
        let target_info = target_info.clone();
        let writer = target.clone();
        tokio::task::spawn_blocking(move || {
            storage.copy_session_data_as_sync(&source, &target_info, options, &writer)
        })
        .await
        .map_err(|e| io::Error::other(format!("spawn_blocking panicked: {e}")))?
    }
    async fn load_prompts_only(&self, info: &Info) -> io::Result<Vec<String>> {
        let updates_path = self.updates_file(info);
        if !updates_path.exists() {
            return Ok(Vec::new());
        }
        tokio::task::spawn_blocking(move || {
            let Some(iter) = super::PromptExtractIterator::open(&updates_path)? else {
                return Ok(Vec::new());
            };
            Ok(super::collect_prompts_from_events(iter))
        })
        .await
        .map_err(io::Error::other)?
    }
    #[tracing::instrument(skip_all, fields(session_id = %info.id))]
    async fn load_assistant_text(&self, info: &Info) -> io::Result<Vec<String>> {
        let updates_path = self.updates_file(info);
        if !updates_path.exists() {
            return Ok(Vec::new());
        }
        tokio::task::spawn_blocking(move || {
            let Some(iter) = super::UpdatesIterator::open(&updates_path)? else {
                return Ok(Vec::new());
            };
            Ok(super::collect_assistant_text(iter))
        })
        .await
        .map_err(io::Error::other)?
    }
    #[tracing::instrument(skip_all, fields(session_id = %info.id))]
    async fn load_tool_metadata(&self, info: &Info) -> io::Result<Vec<String>> {
        let updates_path = self.updates_file(info);
        if !updates_path.exists() {
            return Ok(Vec::new());
        }
        tokio::task::spawn_blocking(move || {
            let Some(iter) = super::UpdatesIterator::open(&updates_path)? else {
                return Ok(Vec::new());
            };
            Ok(super::collect_tool_metadata(iter))
        })
        .await
        .map_err(io::Error::other)?
    }
    fn updates_file_path(&self, info: &Info) -> Option<std::path::PathBuf> {
        Some(self.updates_file(info))
    }
    fn rewind_points_file_path(&self, info: &Info) -> Option<std::path::PathBuf> {
        Some(self.rewind_points_file(info))
    }
    async fn append_feedback(
        &self,
        info: &Info,
        entry: &crate::session::persistence::LocalFeedbackEntry,
    ) -> io::Result<()> {
        let path = self.feedback_file(info);
        self.append_jsonl(self.owner(info)?, path, entry).await
    }
    async fn append_btw(
        &self,
        info: &Info,
        entry: &crate::session::persistence::BtwEntry,
    ) -> io::Result<()> {
        let path = self.btw_history_file(info);
        self.append_jsonl(self.owner(info)?, path, entry).await?;
        // The answer is saved; a failed summary write only leaves the session as it was.
        let line = crate::session::persistence::sanitize_rename_title(
            &crate::session::helpers::session_summary::clean_title_text(&entry.question),
        )
        .into_owned();
        if !line.is_empty()
            && let Err(error) = self
                .apply_summary_patch(
                    info,
                    super::summary_write::SummaryPatch {
                        side_summary_if_husk: Some(line),
                        ..Default::default()
                    },
                )
                .await
        {
            tracing::warn!(
                ?error,
                "failed to summarize a session that only has side answers"
            );
        }
        Ok(())
    }
    async fn read_btw_history(
        &self,
        info: &Info,
        limit: usize,
    ) -> io::Result<Vec<crate::session::persistence::BtwEntry>> {
        use super::{BeneathRefusal, open_beneath_nofollow};
        use crate::session::persistence::BtwEntry;

        if limit == 0 {
            return Ok(Vec::new());
        }
        let path = Self::session_dir(self, info).join(BTW_HISTORY_FILE);
        let base = match &self.dir_mode {
            SessionDirMode::FromRoot(root) | SessionDirMode::Explicit(root) => root.clone(),
        };
        let session_id = info.id.to_string();
        tokio::task::spawn_blocking(move || {
            let relative = path.strip_prefix(&base).map_err(io::Error::other)?;
            let file = match open_beneath_nofollow(&base, relative) {
                Ok(file) => file,
                Err(BeneathRefusal::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(BeneathRefusal::Io(error)) => return Err(error),
                Err(BeneathRefusal::Refused(reason)) => {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, reason));
                }
            };
            let mut recent = std::collections::VecDeque::new();
            copy::for_each_jsonl_line_capped(
                io::BufReader::new(file),
                copy::MAX_JSONL_LINE_BYTES,
                true,
                |_, line| {
                    match serde_json::from_slice::<BtwEntry>(line) {
                        Ok(entry) if entry.success && entry.parent_session_id == session_id => {
                            // Requests can complete in a different order than they were asked.
                            let index = recent.partition_point(|saved: &BtwEntry| {
                                saved.asked_at <= entry.asked_at
                            });
                            recent.insert(index, entry);
                            if recent.len() > limit {
                                recent.pop_front();
                            }
                        }
                        Ok(_) => {}
                        Err(_) => tracing::warn!("skipping unreadable /btw history record"),
                    }
                    Ok(std::ops::ControlFlow::Continue(()))
                },
            )?;
            Ok(recent.into())
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn write_compaction_checkpoint(
        &self,
        info: &Info,
        checkpoint: &crate::extensions::notification::CompactionCheckpointFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("compaction_checkpoints");
        let path = dir.join(format!("{}.json", checkpoint.checkpoint_id));
        let bytes = serde_json::to_vec_pretty(checkpoint)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let adapter = self.clone();
        let w = self.owner(info)?;
        tokio::task::spawn_blocking(move || {
            // The probes stand for the directory and file syncs the writer does (fault injection in tests).
            #[cfg(test)]
            if let Some(probe) = &adapter.parent_sync_probe {
                probe()?;
            }
            w.create_dir_sync(w.rel_of(&dir)?)?;
            #[cfg(test)]
            if let Some(probe) = &adapter.file_sync_probe {
                probe()?;
            }
            let _ = &adapter;
            super::write_bytes_atomic_as(&w, &path, &bytes)
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn write_compaction_witness(
        &self,
        info: &Info,
        checkpoint: &crate::extensions::notification::CompactionCheckpointFile,
    ) -> io::Result<()> {
        let session_dir = self.session_dir(info);
        let checkpoint = checkpoint.clone();
        let w = self.owner(info)?;
        tokio::task::spawn_blocking(move || {
            compaction_witness::write_compaction_witness_sync(&w, &session_dir, &checkpoint)
        })
        .await
        .map_err(io::Error::other)?
    }
    async fn compaction_activated(&self, info: &Info, checkpoint_id: &str) {
        let session_dir = self.session_dir(info);
        let checkpoint_id = checkpoint_id.to_string();
        let w = match self.owner(info) {
            Ok(w) => w,
            Err(error) => {
                tracing::warn!(%error, "compaction witness not updated: no session writer");
                return;
            }
        };
        let _ = tokio::task::spawn_blocking(move || {
            compaction_witness::compaction_activated_sync(&w, &session_dir, &checkpoint_id)
        })
        .await;
    }
    async fn unapplied_compaction_projection(&self, info: &Info) -> Option<Vec<ConversationItem>> {
        let session_dir = self.session_dir(info);
        tokio::task::spawn_blocking(move || {
            compaction_witness::unapplied_compaction_projection(&session_dir)
        })
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "compaction witness check stopped; resuming from chat_history.jsonl");
            None
        })
    }
    async fn write_compaction_request(
        &self,
        info: &Info,
        request: &crate::extensions::notification::CompactionRequestFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("compaction_requests");
        let path = dir.join(format!("{}.json", request.request_id));
        let bytes = serde_json::to_vec_pretty(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as_async(&self.owner(info)?, &path, bytes).await
    }
    async fn write_recap_request(
        &self,
        info: &Info,
        request: &crate::extensions::notification::RecapRequestFile,
    ) -> io::Result<()> {
        let dir = self.session_dir(info).join("recap_requests");
        let path = dir.join(format!("{}.json", request.request_id));
        let bytes = serde_json::to_vec_pretty(request)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        super::write_bytes_atomic_as_async(&self.owner(info)?, &path, bytes).await
    }
    async fn write_compaction_segment(
        &self,
        info: &Info,
        segment: &crate::extensions::notification::CompactionSegmentFile,
    ) -> io::Result<()> {
        use fuigo_compaction_transcript::{
            COMPACTION_DIR, INDEX_FILE, INDEX_HEADER, extract_keywords, render_index_row,
            render_segment_md, segment_filename,
        };
        use tokio::io::AsyncWriteExt;
        let base = self.session_dir(info).join(COMPACTION_DIR);
        let w = self.owner(info)?;
        w.create_dir(w.rel_of(&base)?.to_path_buf()).await?;
        let index = next_compaction_segment_index(&base).await;
        let mut md = render_segment_md(
            &segment.items,
            &segment.summary,
            index,
            segment.detail,
            &segment.timestamp,
        );
        if let Some((id, prompt_index)) = &segment.checkpoint {
            md = md.replacen(
                "## Segment metadata\n",
                &format!(
                    "## Segment metadata\n- Checkpoint: {id}\n- Next prompt: {prompt_index}\n"
                ),
                1,
            );
        }
        let segment_path = base.join(segment_filename(index));
        super::write_bytes_atomic_as_async(&w, &segment_path, md.clone().into_bytes()).await?;
        let index_path = base.join(INDEX_FILE);
        let needs_header = !tokio::fs::try_exists(&index_path).await.unwrap_or(false);
        let keywords = extract_keywords(&segment.summary);
        let row = render_index_row(index, segment.items.len(), md.len(), &keywords);
        let mut bytes = Vec::new();
        if needs_header {
            bytes.extend_from_slice(INDEX_HEADER.as_bytes());
        }
        bytes.extend_from_slice(row.as_bytes());
        w.append(w.rel_of(&index_path)?.to_path_buf(), bytes).await
    }
    async fn read_compaction_checkpoint(
        &self,
        info: &Info,
        checkpoint_file: &str,
    ) -> io::Result<crate::extensions::notification::CompactionCheckpointFile> {
        let dir = self.session_dir(info);
        let checkpoint_file = checkpoint_file.to_owned();
        let bytes = tokio::task::spawn_blocking(move || {
            crate::extensions::notification::read_contained_checkpoint(&dir, &checkpoint_file)
        })
        .await
        .map_err(io::Error::other)??;
        serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}
/// Max decoded size for a data-URI image loaded from persisted history.
/// Generous (20 MB): fresh images use 5 MB, but loaded ones just need sanity-checking.
const MAX_LOADED_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// Strip data-URI images the API would reject from loaded conversation items, so a poisoned history recovers instead of 400ing on every turn.
/// The verdicts come from [`persisted_image_reject_reason`](crate::session::image_normalize::persisted_image_reject_reason).
/// They cover malformed/oversized payloads, truncated or API-rejected formats, and dimensions outside the floors/ceiling.
/// User parts become a text placeholder; `ToolResultItem.images` entries are removed.
/// HTTP(S) URLs are left untouched.
///
/// Returns the number of images stripped.
pub(crate) fn strip_invalid_images(items: &mut [ConversationItem]) -> usize {
    fn invalid(part: &ContentPart) -> bool {
        match part {
            ContentPart::Image { url } => url.starts_with("data:") && !is_valid_data_uri_image(url),
            _ => false,
        }
    }
    let mut stripped = 0usize;
    for item in items.iter_mut() {
        match item {
            ConversationItem::User(user) => {
                for part in user.content.iter_mut() {
                    if invalid(part) {
                        *part = ContentPart::Text {
                            text: std::sync::Arc::<str>::from(
                                "[image removed \u{2014} invalid data]",
                            ),
                        };
                        stripped += 1;
                    }
                }
            }
            ConversationItem::ToolResult(t) => {
                let before = t.images.len();
                t.retain_images(|_, part| !invalid(part));
                stripped += before - t.images.len();
            }
            _ => {}
        }
    }
    stripped
}
/// Check that a `data:` URI has a valid `;base64,` header and decodable payload within the size limit.
fn is_valid_data_uri_image(url: &str) -> bool {
    use base64::Engine as _;
    let after_data = match url.strip_prefix("data:") {
        Some(s) => s,
        None => return false,
    };
    let comma = match after_data.find(',') {
        Some(i) => i,
        None => return false,
    };
    let header = &after_data[..comma];
    let payload = &after_data[comma + 1..];
    if !header
        .as_bytes()
        .windows(7)
        .any(|w| w.eq_ignore_ascii_case(b";base64"))
    {
        return false;
    }
    if payload.len() * 3 / 4 > MAX_LOADED_IMAGE_BYTES {
        return false;
    }
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(payload) else {
        return false;
    };
    match crate::session::image_normalize::persisted_image_reject_reason(&bytes) {
        None => true,
        Some(reason) => {
            tracing::warn!(reason, "stripping unsendable image from loaded history");
            false
        }
    }
}
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod durable_tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests;
#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod worktree_heal_tests;
