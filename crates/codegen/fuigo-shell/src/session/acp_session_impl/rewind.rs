//! Rewind concern for `SessionActor`: rewind points, cross-compaction replay detection, and `handle_rewind`.

use super::*;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use fuigo_workspace::session::file_state::{
    FileIdentity, FlexiblePath, RewindPoint, RewindPointMeta, SkipReason,
};
use fuigo_workspace::session::shell_snapshot::{
    self as snapshots, DisabledReason, PathState, ShellSnapshotStore, SnapshotOutcome,
};

use crate::session::acp_types::{HeadMoved, NotRestoredFile};

/// How long a rewind waits for the persistence actor to start one of its rewind_points requests (P146). Once started,
/// a request is bounded by the storage's own lock wait.
const REWIND_POINTS_QUEUE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
/// How often a rewind's write, refused because the history moved on since its plan, is planned again before it gives up.
const REWIND_REPLANS: usize = 3;

impl SessionActor {
    pub(super) async fn close_rewind_window(&self) {
        let mut state = self.state.lock().await;
        state.rewindable = false;
    }

    /// Returns the `prompt_index → num_file_snapshots` map from the on-disk snapshot index (independent of the chat-state prompt index).
    /// The bridge joins these onto the server's rewind points.
    pub(super) async fn rewind_file_counts(&self) -> std::collections::HashMap<usize, usize> {
        self.file_state_tracker
            .get_rewind_point_metas()
            .await
            .into_iter()
            .map(|m| (m.prompt_index, m.num_file_snapshots))
            .collect()
    }

    /// Get available rewind points for this session.
    ///
    /// Every prompt is a checkpoint: the list always contains `[0, 1, ..., N-1]` where N is the current prompt_index.
    /// File snapshots may or may not exist for each checkpoint (indicated by `has_file_changes`).
    pub(super) async fn get_rewind_points(&self) -> RewindPointsResponse {
        // Metadata only: don't load the (huge) file-content snapshots just to render the picker
        let file_metas = self.file_state_tracker.get_rewind_point_metas().await;

        // Query prompt state from the chat state actor.
        let snapshot = self.chat_state_handle.snapshot().await;
        let (prompts, current_prompt_index) = match snapshot {
            Some(ref s) => (s.prompt_texts.clone(), s.prompt_index),
            None => (vec![], 0),
        };

        // Build a lookup of which prompt indices have file snapshots.
        let file_meta_map: std::collections::HashMap<
            usize,
            &fuigo_workspace::session::file_state::RewindPointMeta,
        > = file_metas.iter().map(|m| (m.prompt_index, m)).collect();

        // The turns the runtime started on its own (a finished background task, a workflow result, a goal nudge, ...) are not offered:
        // the picker lists what the user typed
        let updates_path =
            crate::session::persistence::session_dir(&self.session_info).join("updates.jsonl");
        let automatic = tokio::task::spawn_blocking(move || {
            crate::session::storage::collect_automatic_prompt_indices(&updates_path)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

        // Shell-made changes per prompt (F3 §3.6): the files a rewind restores, or "unknown" with why.
        let shell_counts = self.shell_change_counts(&file_metas).await;
        let unknown_reason = self.shell_unknown_reason().await;

        // Generate a rewind point for every user-typed prompt 0..current_prompt_index.
        let rewind_points = (0..current_prompt_index)
            .filter(|idx| !automatic.contains(idx))
            .map(|idx| {
                let prompt_preview = prompts.get(idx).and_then(|text| {
                    let clean_text = extract_user_query(text);
                    let first_line = clean_text
                        .lines()
                        .map(|l| l.trim())
                        .find(|l| !l.is_empty())
                        .unwrap_or("");

                    if first_line.is_empty() {
                        None
                    } else if first_line.chars().count() > 60 {
                        Some(format!("{}...", crate::util::truncate(first_line, 57)))
                    } else {
                        Some(first_line.to_string())
                    }
                });

                let file_meta = file_meta_map.get(&idx);
                let num_file_snapshots = file_meta.map_or(0, |m| m.num_file_snapshots);
                let created_at = file_meta
                    .map(|m| m.created_at.to_rfc3339())
                    .unwrap_or_default();

                let num_shell_windows = file_meta.map_or(0, |m| m.num_shell_windows);
                // No window, or one that only partly knows the prompt (R-42 (6), (7)).
                let shell_unknown = file_meta
                    .is_some_and(|m| m.shell_ran && (num_shell_windows == 0 || m.shell_partial));
                RewindPointInfo {
                    prompt_index: idx,
                    created_at,
                    num_file_snapshots,
                    // A shell-only prompt restores files too, so it is not "conversation only".
                    has_file_changes: num_file_snapshots > 0 || num_shell_windows > 0,
                    prompt_preview,
                    shell_files: shell_counts.get(&idx).copied().unwrap_or(0),
                    shell_unknown,
                    shell_note: shell_unknown.then(|| {
                        if num_shell_windows == 0 {
                            unknown_reason.clone()
                        } else {
                            PARTLY_SAVED.to_owned()
                        }
                    }),
                }
            })
            .collect();

        RewindPointsResponse { rewind_points }
    }

    /// Load user prompts from `updates.jsonl` in chronological order.
    ///
    /// Each `UserMessageChunk` sequence is merged into a single prompt string.
    /// `RewindMarker` entries truncate the list back to the marker's target so only prompts from the current timeline are returned.
    ///
    /// Uses [`prompt_extract_events`](crate::session::storage::prompt_extract_events), which peeks at the `update.sessionUpdate` discriminant field without fully deserialising every notification.
    /// This skips large `acp::SessionNotification` allocations for the many update types (tool calls, assistant chunks) prompt extraction ignores.
    pub(super) fn load_user_prompts_from_updates(
        updates_path: &std::path::Path,
    ) -> std::io::Result<Vec<String>> {
        use crate::session::storage::{collect_prompts_from_events, prompt_extract_events};

        let bytes = match crate::session::storage::updates_cache::read(updates_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        let iter = prompt_extract_events(&bytes);

        tracing::debug!(
            path = %updates_path.display(),
            "load_user_prompts_from_updates: starting selective scan"
        );

        let prompts = collect_prompts_from_events(iter);

        tracing::debug!(
            prompt_count = prompts.len(),
            "load_user_prompts_from_updates: done"
        );

        Ok(prompts)
    }

    /// Check whether a rewind must replay `updates.jsonl` to reconstruct the conversation: replay whenever a compaction has occurred.
    ///
    /// Compaction collapses N+1 user messages into ~3, so the conversation in memory no longer has the User count `prompt_index` implies.
    /// `truncate_to_prompt_index` counts User items to find the cut point, so it is wrong for ALL post-compaction targets, not just at the boundary.
    /// `replay_to_prompt` reads `updates.jsonl` from scratch and handles compaction checkpoints correctly, whatever the target position.
    fn needs_compaction_replay(snapshot: Option<&fuigo_chat_state::ChatStateSnapshot>) -> bool {
        let last = snapshot.and_then(|s| s.last_compaction_prompt_index);
        match last {
            Some(compaction_at) => {
                tracing::info!(
                    compaction_at,
                    "Compaction detected — using replay for rewind"
                );
                true
            }
            None => false,
        }
    }

    /// Handle a rewind request with mode support.
    ///
    /// "Rewind to N" restores the state from before prompt N ran; prompts 0..N-1 are kept.
    ///
    /// Modes:
    /// - `All`: roll back both conversation and files
    /// - `ConversationOnly`: roll back conversation, leave files untouched
    /// - `FilesOnly`: roll back files, leave conversation untouched
    pub(super) async fn handle_rewind(
        &self,
        request: RewindRequest,
    ) -> anyhow::Result<RewindResponse> {
        let target_index = request.target_prompt_index;
        let mode = request.mode;
        let wants_file_revert = matches!(mode, RewindMode::All | RewindMode::FilesOnly);
        let wants_conversation_rewind =
            matches!(mode, RewindMode::All | RewindMode::ConversationOnly);
        // A conversation rewind rewrites chat_history.jsonl without an acknowledgement. While a load-time repair still
        // owes its backup that rewrite is refused, and memory and transcript would show the rewind while the file kept
        // the dropped turns (P96). Refuse before anything changes, files included.
        if wants_conversation_rewind
            && let Some(error) =
                crate::session::storage::jsonl::load_repair::history_rewrite_refusal(
                    &self.session_info,
                    self.rebuild_spec.session_writer.as_ref(),
                    "rewind the conversation",
                )
        {
            tracing::warn!(session_id = %self.session_info.id, %error, "rewind refused");
            return Ok(RewindResponse {
                success: false,
                target_prompt_index: target_index,
                mode,
                reverted_files: vec![],
                clean_files: vec![],
                conflicts: vec![],
                prompt_text: None,
                error: Some(error),
                context_tokens: None,
                not_restored: vec![],
                head_moved: None,
                unchecked: vec![],
            });
        }
        // A running idle compaction is cancelled and waited for (bounded) before anything is read, and none runs until
        // the rewind ends (the hold drops on every way out): its commit cannot land under the rewind.
        let _idle_hold = self.hold_idle_work().await;
        self.signals_handle().mark_reverted();

        let _strip_guard = if request.force && wants_conversation_rewind {
            Some(self.prepare_image_strips_for_rewind().await)
        } else {
            None
        };

        // Validate: target must be less than current prompt_index
        // FilesOnly reverts the on-disk snapshot index (bounded by `get_rewind_points`, not the conversation), so it is exempt
        // In bridge mode the conversation lives server-side and the chat-state prompt index is empty
        let current_prompt_index = self.chat_state_handle.get_prompt_index().await;
        if mode != RewindMode::FilesOnly && target_index >= current_prompt_index {
            return Ok(RewindResponse {
                success: false,
                target_prompt_index: target_index,
                mode,
                reverted_files: vec![],
                clean_files: vec![],
                conflicts: vec![],
                prompt_text: None,
                error: Some(format!(
                    "Cannot rewind to prompt #{} — current prompt index is {}. \
                     Valid targets: 0..{}",
                    target_index,
                    current_prompt_index,
                    current_prompt_index.saturating_sub(1)
                )),
                context_tokens: None,
                not_restored: vec![],
                head_moved: None,
                unchecked: vec![],
            });
        }

        // ── Build file revert preview (for All and FilesOnly modes) ─────
        let mut clean_files = Vec::new();
        let mut conflicts = Vec::new();

        // Collect files that would be reverted and detect conflicts; this is read-only
        let mut files_to_revert: std::collections::HashMap<
            fuigo_workspace::session::file_state::FlexiblePath,
            Option<String>,
        > = std::collections::HashMap::new();
        // Shell-made changes (F3 §3.4): restored from the workspace tree snapshots, planned here, read-only.
        let mut shell = ShellRewindPlan::default();
        // What each file-tool target's newest write left there (R-42).
        let mut identities: HashMap<FlexiblePath, Option<FileIdentity>> = HashMap::new();
        // R-55: file-tool targets restored as 1.0.50, with no identity check (a legacy record, or one the backend
        // could not report).
        let mut unchecked: Vec<String> = Vec::new();
        // R-71 (1): per file-tool target with a before-image (and not marked unknown by an undone window), the bytes
        // the tool's newest write left there.
        let mut tool_after: HashMap<FlexiblePath, String> = HashMap::new();

        if wants_file_revert {
            // The saved file contents of a resumed session load lazily. A read that fails must stop the rewind here:
            // planning from the in-memory points alone would skip the unloaded files, rewind the conversation, and a
            // later successful load inside `truncate_from` would then drop those snapshots (P111).
            // A damaged row stops only the rewinds that may need it, and the refusal says which still work (P114).
            let all_points = match self
                .file_state_tracker
                .try_get_rewind_points_for(target_index)
                .await
            {
                Ok(points) => points,
                Err(unavailable) => {
                    // FilesOnly targets are not bounded by the conversation (in bridge mode it is not even here).
                    let valid_targets_below =
                        (mode != RewindMode::FilesOnly).then_some(current_prompt_index);
                    return Ok(RewindResponse {
                        success: false,
                        target_prompt_index: target_index,
                        mode,
                        reverted_files: vec![],
                        clean_files: vec![],
                        conflicts: vec![],
                        prompt_text: None,
                        error: Some(unavailable.refusal_message(
                            target_index,
                            valid_targets_below,
                            true,
                        )),
                        context_tokens: None,
                        not_restored: vec![],
                        head_moved: None,
                        unchecked: vec![],
                    });
                }
            };

            for point in all_points.iter().filter(|p| p.prompt_index >= target_index) {
                for (path, before_snapshot) in &point.file_snapshots {
                    // Only keep the earliest snapshot for each file
                    files_to_revert
                        .entry(path.clone())
                        .or_insert_with(|| before_snapshot.content.clone());
                }
            }

            identities = file_tool_identities(&all_points);
            // Fable R4 M3: a device number can change across a remount or a reboot. The same inode on another device is
            // checked as a legacy record: restored as 1.0.50 and listed as not checked.
            for (path, id) in identities.iter_mut() {
                if let Some(FileIdentity::Object { dev, ino, link }) = *id
                    && let Some(FileIdentity::Object {
                        dev: now_dev,
                        ino: now_ino,
                        link: now_link,
                    }) = FileIdentity::of(&path.to_absolute(self.tool_context.cwd.as_path()))
                    && now_dev != dev
                    && (now_ino, now_link) == (ino, link)
                {
                    *id = None;
                }
            }
            shell = match self
                .plan_shell_rewind(&all_points, target_index, &mut files_to_revert, &identities)
                .await
            {
                Ok(plan) => plan,
                Err(why) => {
                    tracing::warn!(%why, "rewind refused: a shell window it undoes cannot be read");
                    return Ok(RewindResponse {
                        success: false,
                        target_prompt_index: target_index,
                        mode,
                        reverted_files: vec![],
                        clean_files: vec![],
                        conflicts: vec![],
                        prompt_text: None,
                        error: Some(format!(
                            "Rewind to prompt #{target_index} was not started: {why}, so Fuigo cannot tell what \
                             those turns changed. Nothing was changed."
                        )),
                        context_tokens: None,
                        not_restored: vec![],
                        head_moved: None,
                        unchecked: vec![],
                    });
                }
            };
            let cwd = self.tool_context.cwd.as_path();
            for (path, before) in &files_to_revert {
                let after = all_points
                    .iter()
                    .rev()
                    .find_map(|p| p.after_snapshots.get(path))
                    .and_then(|s| s.content.clone());
                if let (Some(_), Some(after), Some(key)) = (before, after, session_key(path, cwd))
                    && !shell.unknown_seen.contains(&key)
                {
                    tool_after.insert(path.clone(), after);
                }
            }
            let held = self.tool_bytes_held(&tool_after).await;
            shell.guard_identities(&mut files_to_revert, &identities, &held, cwd);
            unchecked = files_to_revert
                .keys()
                .filter(|k| identities.get(*k).copied().flatten().is_none())
                .map(|k| session_key(k, cwd).unwrap_or_else(|| k.to_string()))
                .collect();
            unchecked.sort();

            // Build conflict/clean lists for the preview
            for path in files_to_revert.keys() {
                // The newest after-state is a shell window's: compared by raw blob below (F3 §3.4 step 2).
                if session_key(path, cwd).is_some_and(|k| shell.window_baselines.contains_key(&k)) {
                    continue;
                }
                let current_content = self
                    .tool_context
                    .fs
                    .try_read_to_string(path)
                    .await
                    .unwrap_or(None);

                // Find the latest after_snapshot for this file (what the agent most recently left it as) for conflict detection
                let after_content = all_points
                    .iter()
                    .rev()
                    .find_map(|p| p.after_snapshots.get(path))
                    .and_then(|s| s.content.clone());

                let is_clean = current_content == after_content;

                if is_clean {
                    clean_files.push(path.to_string());
                } else {
                    let conflict_type = if current_content.is_none() && after_content.is_some() {
                        "deleted_externally"
                    } else if current_content.is_some() && after_content.is_none() {
                        "created_externally"
                    } else {
                        "modified_externally"
                    };
                    conflicts.push(RewindConflictInfo {
                        path: path.to_string(),
                        conflict_type: conflict_type.to_string(),
                    });
                }
            }
            // Paths the shell domain restores whose newest after-state is a file tool's: today's content check.
            // Raw bytes: a file that cannot be read (or is not UTF-8) is Unknown, never absent.
            for path in &shell.file_tool_baselines {
                let abs = FlexiblePath::Absolute(cwd.join(path));
                let Ok(current) = self.tool_context.fs.try_read_file(&abs).await else {
                    conflicts.push(RewindConflictInfo {
                        path: path.clone(),
                        conflict_type: STATE_UNKNOWN.to_string(),
                    });
                    continue;
                };
                let after = all_points
                    .iter()
                    .rev()
                    .find_map(|p| {
                        p.after_snapshots
                            .iter()
                            .find(|(k, _)| session_key(k, cwd).as_deref() == Some(path))
                    })
                    .and_then(|(_, s)| s.content.clone())
                    .map(String::into_bytes);
                match conflict_kind(current.is_some(), after.is_some(), current == after) {
                    None => {
                        shell.tool_expect.insert(path.clone(), after);
                        clean_files.push(path.clone());
                    }
                    Some(kind) => conflicts.push(RewindConflictInfo {
                        path: path.clone(),
                        conflict_type: kind.to_string(),
                    }),
                }
            }
            // Paths whose newest after-state is a window's: the raw bytes now against that window's end blob, so an
            // EOL-only edit is a conflict.
            match shell.window_conflicts().await {
                Ok((clean, found)) => {
                    clean_files.extend(clean);
                    conflicts.extend(found);
                }
                Err(error) => {
                    tracing::warn!(%error, "rewind: shell-changed files could not be checked; the rewind is refused");
                    return Ok(RewindResponse {
                        success: false,
                        target_prompt_index: target_index,
                        mode,
                        reverted_files: vec![],
                        clean_files: vec![],
                        conflicts: vec![],
                        prompt_text: None,
                        error: Some(format!(
                            "Rewind to prompt #{target_index} was not started: the files shell commands changed \
                             could not be checked ({error:#}). Nothing was changed."
                        )),
                        context_tokens: None,
                        not_restored: vec![],
                        head_moved: None,
                        unchecked: vec![],
                    });
                }
            }
        }

        // A path something else changed between two undone turns: the next turn started from bytes the earlier one did
        // not leave, so restoring the earliest state would drop that change. A conflict even when it is clean now.
        for path in &shell.discontinuous {
            if let Some(i) = clean_files.iter().position(|c| c == path) {
                clean_files.remove(i);
                conflicts.push(RewindConflictInfo {
                    path: path.clone(),
                    conflict_type: "modified_externally".to_string(),
                });
            }
        }
        shell.clean = clean_files.iter().cloned().collect();

        // An execute that names the conflicts it may overwrite (an empty list after a clean preview) overwrites no
        // other: a file that changed since the preview stops the rewind here, before anything changes.
        if request.force
            && let Some(approved) = &request.approved_conflicts
        {
            let mut new: Vec<&str> = conflicts
                .iter()
                .map(|c| c.path.as_str())
                .filter(|p| !approved.iter().any(|a| a == p))
                .collect();
            if !new.is_empty() {
                new.sort();
                new.dedup();
                let error = format!(
                    "Rewind to prompt #{target_index} was not started: {} changed after the rewind was previewed. \
                     Nothing was changed; run the rewind again to review them.",
                    new.join(", ")
                );
                return Ok(RewindResponse {
                    success: false,
                    target_prompt_index: target_index,
                    mode,
                    reverted_files: vec![],
                    clean_files,
                    conflicts,
                    prompt_text: None,
                    error: Some(error),
                    context_tokens: None,
                    not_restored: shell.not_restored,
                    head_moved: shell.head_moved,
                    unchecked,
                });
            }
        }

        // ── Preview mode (force=false): pure dry run, no mutations ────
        // Return what WOULD happen so the TUI can show a confirmation modal
        if !request.force {
            let error = if !conflicts.is_empty() {
                Some("External modifications detected. Confirm to revert anyway.".to_string())
            } else {
                None
            };
            return Ok(RewindResponse {
                success: false,
                target_prompt_index: target_index,
                mode,
                reverted_files: vec![],
                clean_files,
                conflicts,
                prompt_text: None,
                error,
                context_tokens: None,
                not_restored: shell.not_restored,
                head_moved: shell.head_moved,
                unchecked,
            });
        }

        // ── Commit mode (force=true): execute the rewind ─────────────

        // Everything that can fail without touching the project comes first (P111, DI-01). The target conversation is
        // built before any project file is restored or deleted: a rewind across a compaction replays updates.jsonl and
        // reads checkpoint files, and when that fails nothing may have changed on disk.
        let planned_conversation = if wants_conversation_rewind {
            match self.plan_conversation_rewind(target_index).await? {
                Ok(plan) => Some(plan),
                Err(error) => {
                    return Ok(RewindResponse {
                        success: false,
                        target_prompt_index: target_index,
                        mode,
                        reverted_files: vec![],
                        clean_files: vec![],
                        conflicts: vec![],
                        prompt_text: None,
                        error: Some(error),
                        context_tokens: None,
                        not_restored: vec![],
                        head_moved: None,
                        unchecked: vec![],
                    });
                }
            }
        } else {
            None
        };

        // Every forced rewind rewrites rewind_points.jsonl (a file rewind drops the undone prompts' saved file versions,
        // a conversation-only rewind folds them). Its lock is taken now, before anything changes, and held until the
        // rewind is done: another Fuigo process stuck holding it refuses the rewind here with nothing changed, instead
        // of the rewrite being dropped after the rewind was reported done (P146, K19). Every early return below drops
        // the lock.
        let rewind_points_lock = match self.lock_rewind_points_for_rewind().await {
            Ok(lock) => lock,
            Err(error) => {
                tracing::warn!(%error, target_index, "rewind refused: rewind_points.jsonl cannot be rewritten now");
                return Ok(RewindResponse {
                    success: false,
                    target_prompt_index: target_index,
                    mode,
                    reverted_files: vec![],
                    clean_files: vec![],
                    conflicts: vec![],
                    prompt_text: None,
                    error: Some(format!(
                        "Rewind to prompt #{target_index} was not started: this session's saved file history \
                         (rewind_points.jsonl) could not be locked for the rewind ({error}). Another Fuigo process \
                         may be writing it. Nothing was changed; run the same rewind again."
                    )),
                    context_tokens: None,
                    not_restored: vec![],
                    head_moved: None,
                    unchecked: vec![],
                });
            }
        };

        // A durable copy left by an earlier rewind that did not finish (P146): rewind_points.jsonl may have lost rows
        // only that copy still holds. Refused, with what to do, before anything changes.
        let pre_rewind = crate::session::storage::rewind_points_pre_rewind_copy(
            &crate::session::persistence::session_dir(&self.session_info)
                .join("rewind_points.jsonl"),
        );
        // `symlink_metadata`, never `exists()`: a link planted at that path (even a dangling one) is a leftover, and is
        // never followed.
        if pre_rewind.symlink_metadata().is_ok() {
            return Ok(RewindResponse {
                success: false,
                target_prompt_index: target_index,
                mode,
                reverted_files: vec![],
                clean_files: vec![],
                conflicts: vec![],
                prompt_text: None,
                error: Some(format!(
                    "Rewind to prompt #{target_index} was not started: an earlier rewind of this session did not \
                     finish, and {} holds this session's saved file history from before it. Delete it; move it \
                     over rewind_points.jsonl only if the transcript still shows the turns that rewind should have \
                     removed. Then run the rewind again. Nothing was changed.",
                    pre_rewind.display()
                )),
                context_tokens: None,
                not_restored: vec![],
                head_moved: None,
                unchecked: vec![],
            });
        }

        // The journal the rewrite below writes before its durable copy names the conversation this rewind saves (P164,
        // K19), so that a load after Fuigo is killed in the middle of the rewind can tell whether it went through. The
        // fingerprint is of the bytes the save writes; a conversation that cannot be written that way could not be
        // saved either, so the rewind is refused here with nothing changed.
        // The RewindMarker's timestamp is chosen now and named in the journal too: that marker, and no other, shows
        // this rewind went through.
        let marker_created_at = chrono::Utc::now().to_rfc3339();
        let conversation_commit = match &planned_conversation {
            None => None,
            Some(plan) => {
                match crate::session::storage::ContentFingerprint::of_jsonl(&plan.conversation) {
                    Ok(after) => Some(crate::session::storage::RewindConversation {
                        after,
                        marker_created_at: marker_created_at.clone(),
                    }),
                    Err(error) => {
                        tracing::warn!(%error, target_index, "rewind refused: the rewound conversation cannot be written");
                        return Ok(RewindResponse {
                            success: false,
                            target_prompt_index: target_index,
                            mode,
                            reverted_files: vec![],
                            clean_files: vec![],
                            conflicts: vec![],
                            prompt_text: None,
                            error: Some(format!(
                                "Rewind to prompt #{target_index} was not started: the rewound conversation cannot be \
                             written ({error}). Nothing was changed."
                            )),
                            context_tokens: None,
                            not_restored: vec![],
                            head_moved: None,
                            unchecked: vec![],
                        });
                    }
                }
            }
        };

        // The bytes the journal names: a plan made again before the write may only write these.
        let planned_fingerprint = conversation_commit
            .as_ref()
            .map(|commit| commit.after.clone());

        // Execute file revert. A file that cannot be restored or deleted is reported, never counted as reverted (DI-02).
        let mut reverted_files = Vec::new();
        let mut failed_files: Vec<(String, String)> = Vec::new();
        // R-65 (1): what the writes below left at the file-tool targets, for the saved points.
        let mut rewound = Vec::new();
        if wants_file_revert {
            // Shell-made changes from the start trees, in two phases around the file-tool reverts: deletes first (a
            // link a command made goes before any write below it), writes last. Both through held folder handles.
            let cwd = self.tool_context.cwd.as_path().to_path_buf();
            // A delete target that was clean at the check above and changed since is left as it is.
            let delete_paths: Vec<String> = shell.deletes.values().flatten().cloned().collect();
            let moved = shell
                .changed_since_check(&delete_paths, &self.tool_context.fs, &cwd)
                .await;
            shell.keep_changed(&moved);
            let mut shell_done = shell.restore(false).await;
            // Grok R4 M: a shell delete the restore kept (R-23) leaves what is below it as it is: a file-tool target
            // there is a not-restored line, as the preview's unknown conflict said, never a failure.
            let kept: HashSet<String> = shell
                .not_restored
                .iter()
                .map(|n| n.path.clone())
                .filter(|p| shell.deletes.values().flatten().any(|d| d == p))
                .collect();
            // R-71 (1), checked again now the shell deletes ran.
            let held = self.tool_bytes_held(&tool_after).await;
            // R-71 (2), (3): a target with a known identity is staged (its temp written, not yet renamed); what each
            // staged file will leave at its path is saved before any of them replaces its path.
            let mut staged = Vec::new();
            // What each restore write or delete left at its path, from the write itself (R-71 (2)).
            let mut left: Vec<(std::path::PathBuf, FileIdentity)> = Vec::new();
            for (rel_path, content) in files_to_revert {
                let expected = identities.get(&rel_path).copied().flatten();
                let known = shell.saw_known(&rel_path, &cwd);
                let saw = known || held.contains(&rel_path);
                // Legacy records (R-42 (4)); an identity decides the rest, checked again now the shell deletes ran.
                let refused = if expected.is_none() && shell.through_link(&rel_path, &cwd) {
                    Some(LINK_NOW)
                } else if !identity_holds(expected, &rel_path, &cwd, &HashSet::new(), saw) {
                    Some(REPLACED)
                } else {
                    None
                };
                if let (Some(reason), Some(key)) = (refused, session_key(&rel_path, &cwd))
                    && key
                        .match_indices('/')
                        .any(|(i, _)| kept.contains(&key[..i]))
                {
                    shell.not_restored.push(NotRestoredFile {
                        path: key,
                        reason: reason.to_owned(),
                    });
                    continue;
                }
                let abs = rel_path.to_absolute(&cwd);
                let outcome = match (&content, expected) {
                    _ if refused == Some(LINK_NOW) => Err(
                        "could not restore it: it or a folder in its path is now a link".to_owned(),
                    ),
                    _ if refused.is_some() => Err(format!("could not restore it: {REPLACED}")),
                    (Some(data), Some(expected)) => {
                        match stage_restore(abs.clone(), data.clone().into_bytes()).await {
                            Ok((replacement, identity)) => {
                                staged.push((
                                    rel_path,
                                    abs,
                                    expected,
                                    known,
                                    replacement,
                                    identity,
                                ));
                                continue;
                            }
                            Err(e) => Err(format!("could not restore it: {e}")),
                        }
                    }
                    (Some(data), None) => self
                        .tool_context
                        .fs
                        .write_file(&rel_path, data.as_bytes())
                        .await
                        .map_err(|e| format!("could not restore it: {e}")),
                    (None, _) => match self.tool_context.fs.exists(&rel_path).await {
                        Ok(false) => Ok(()),
                        Ok(true) => self
                            .tool_context
                            .fs
                            .delete_file(&rel_path)
                            .await
                            .map_err(|e| format!("could not delete it: {e}")),
                        Err(e) => Err(format!("could not check whether it exists: {e}")),
                    }
                    .map(|()| left.push((abs, FileIdentity::deleted()))),
                };
                match outcome {
                    Ok(()) => reverted_files.push(rel_path.to_string()),
                    Err(reason) => {
                        tracing::warn!(path = %rel_path, %reason, "rewind: file not reverted");
                        failed_files.push((rel_path.to_string(), reason));
                    }
                }
            }
            // R-84 (1): the shell writes are staged too, and what they will leave is saved with the file-tool ones.
            let mut shell_staged = shell.stage(true).await;
            let shell_planned: Vec<_> = shell_staged
                .iter()
                .filter_map(|(_, s)| s.as_ref().ok())
                .flat_map(|s| s.identities())
                .map(|(path, identity)| (cwd.join(path), identity))
                .collect();
            // Astra R5 H2: saved first, so a Fuigo killed after a rename below still finds that file after a resume.
            // Killed before its rename, the path still holds the tool's bytes, which R-71 (1) accepts. Paths no record
            // names need no save.
            let planned: Vec<_> = staged
                .iter()
                .map(|(_, abs, _, _, _, identity)| (abs.clone(), *identity))
                .chain(shell_planned.iter().cloned())
                .collect();
            let planned = self
                .file_state_tracker
                .note_rewind_writes(&cwd, &planned)
                .await;
            let mut saved = Ok(());
            if !planned.is_empty() {
                saved = match self
                    .rewrite_rewind_points_for_rewind(
                        crate::session::storage::RewindPointsRewrite::Identities(target_index),
                        planned,
                        None,
                    )
                    .await
                {
                    Ok(undo) => {
                        self.end_kept_rewind_points(undo, target_index).await;
                        Ok(())
                    }
                    Err(error) => Err(error),
                };
            }
            for (rel_path, abs, expected, known, replacement, identity) in staged {
                // R-84 (2): a same-bytes approval holds only while the path still holds those bytes, read again
                // right before its rename.
                let saw = known
                    || match tool_after.get(&rel_path) {
                        Some(after) => {
                            self.tool_context
                                .fs
                                .try_read_to_string(&rel_path)
                                .await
                                .ok()
                                .flatten()
                                .as_ref()
                                == Some(after)
                        }
                        None => false,
                    };
                let outcome = match &saved {
                    Err(e) => Err(format!(
                        "could not restore it: what it leaves there could not be saved first ({e})"
                    )),
                    Ok(())
                        if !identity_holds(
                            Some(expected),
                            &rel_path,
                            &cwd,
                            &HashSet::new(),
                            saw,
                        ) =>
                    {
                        Err(format!("could not restore it: {REPLACED}"))
                    }
                    Ok(()) => tokio::task::spawn_blocking(move || replacement.commit())
                        .await
                        .map_err(std::io::Error::other)
                        .flatten()
                        .map_err(|e| format!("could not restore it: {e}")),
                };
                match outcome {
                    Ok(()) => {
                        #[cfg(test)]
                        after_restore_write(&self.session_info.id.0, &abs);
                        left.push((abs, identity));
                        reverted_files.push(rel_path.to_string());
                    }
                    Err(reason) => {
                        tracing::warn!(path = %rel_path, %reason, "rewind: file not reverted");
                        // The path still holds what it held: its records get that back.
                        left.push((abs, expected));
                        failed_files.push((rel_path.to_string(), reason));
                    }
                }
            }
            let refused = saved
                .as_ref()
                .err()
                .map(|e| format!("what it leaves there could not be saved first ({e})"));
            // A write target that was clean at the check above and changed since is not renamed over.
            let write_paths: Vec<String> = shell_staged
                .iter()
                .flat_map(|(paths, _)| paths.iter().cloned())
                .collect();
            let moved = shell
                .changed_since_check(&write_paths, &self.tool_context.fs, &cwd)
                .await;
            for (paths, staged) in &mut shell_staged {
                if let Ok(staged) = staged {
                    for path in paths.iter().filter(|p| moved.contains(*p)) {
                        staged.refuse(path, snapshots::CHANGED_DURING_REWIND);
                    }
                }
            }
            shell_done.extend(shell.commit(shell_staged, refused).await);
            let mut placed = HashSet::new();
            for (path, outcome) in shell_done {
                match outcome {
                    Ok(identity) => {
                        placed.insert(cwd.join(&path));
                        left.extend(identity.map(|id| (cwd.join(&path), id)));
                        reverted_files.push(path);
                    }
                    Err(reason) => {
                        tracing::warn!(%path, %reason, "rewind: shell-changed file not reverted");
                        failed_files.push((path, reason));
                    }
                }
            }
            // R-84 (1): a shell write saved first and not renamed (failed or kept): its records get back what the path
            // still holds.
            for (abs, _) in shell_planned
                .iter()
                .filter(|(abs, _)| !placed.contains(abs))
            {
                left.extend(
                    identities
                        .iter()
                        .find(|(p, _)| p.to_absolute(&cwd) == *abs)
                        .and_then(|(_, id)| *id)
                        .map(|id| (abs.clone(), id)),
                );
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(killed) = self
                .killed_by_seam(crate::session::storage::rewind_crash_seam::Stage::AfterFileWrites)
            {
                return Ok(killed);
            }
            // R-55 (a): what this rewind wrote or deleted is what a later rewind (or a retry) finds there.
            rewound = self
                .file_state_tracker
                .note_rewind_writes(&cwd, &left)
                .await;
        }

        // A partial file revert stops here, before the conversation is rewound and before any rewind snapshot is dropped.
        // The conversation stays where it was and every snapshot at or after the target is kept, so the same rewind can be
        // run again once the cause is fixed: it restores the remaining files (rewriting the ones already restored with the
        // same contents) and then rewinds the conversation. Rewinding the conversation now would leave it describing a
        // point in time that some files do not match, and dropping the snapshots would lose the only saved contents of
        // the files that were not restored.
        if !failed_files.is_empty() {
            // R-65 (1): the files it did write are saved with what it left there, so the same rewind run again finds
            // them, also after a resume. No row is dropped.
            if !rewound.is_empty() {
                match self
                    .rewrite_rewind_points_for_rewind(
                        crate::session::storage::RewindPointsRewrite::Identities(target_index),
                        rewound,
                        None,
                    )
                    .await
                {
                    Ok(undo) => self.end_kept_rewind_points(undo, target_index).await,
                    Err(error) => {
                        tracing::warn!(%error, target_index, "rewind: what the partial rewind wrote was not saved")
                    }
                }
            }
            failed_files.sort();
            reverted_files.sort();
            let failures = failed_files
                .iter()
                .map(|(path, reason)| format!("{path} ({reason})"))
                .collect::<Vec<_>>()
                .join("; ");
            let restored = if reverted_files.is_empty() {
                "No file was reverted.".to_string()
            } else {
                format!("Reverted: {}.", reverted_files.join(", "))
            };
            let conversation_note = if wants_conversation_rewind {
                " The conversation was not rewound."
            } else {
                ""
            };
            return Ok(RewindResponse {
                success: false,
                target_prompt_index: target_index,
                mode,
                reverted_files,
                clean_files: vec![],
                conflicts,
                prompt_text: None,
                error: Some(format!(
                    "Rewind to prompt #{target_index} is incomplete: {} file(s) could not be reverted: {failures}. \
                     {restored}{conversation_note} The saved file contents are kept; fix the cause and run the \
                     same rewind again.",
                    failed_files.len(),
                )),
                context_tokens: None,
                not_restored: vec![],
                head_moved: None,
                unchecked: vec![],
            });
        }

        // rewind_points.jsonl is rewritten first, under the lock taken above, and the rewind fails here when it cannot
        // be: the conversation stays where it was, every snapshot is kept, and the same rewind can be run again, as
        // when the rewound conversation cannot be saved below (P146, K19). Before P146 this rewrite was sent off last
        // without a reply, and a rewrite that did not land still let the rewind report success.
        let rewrite = if wants_file_revert {
            Some(crate::session::storage::RewindPointsRewrite::TruncateFrom(
                target_index,
            ))
        } else if wants_conversation_rewind {
            Some(crate::session::storage::RewindPointsRewrite::MergeFrom(
                target_index,
            ))
        } else {
            None
        };
        let files_note = |reverted_files: &mut Vec<String>| {
            reverted_files.sort();
            if !wants_file_revert {
                String::new()
            } else if reverted_files.is_empty() {
                " No file needed reverting.".to_string()
            } else {
                format!(" Files reverted: {}.", reverted_files.join(", "))
            }
        };
        let conversation_note = if wants_conversation_rewind {
            " The conversation was not rewound."
        } else {
            ""
        };
        let mut points_kept = None;
        if let Some(rewrite) = rewrite {
            match self
                .rewrite_rewind_points_for_rewind(rewrite, rewound, conversation_commit)
                .await
            {
                Ok(kept) => points_kept = Some(kept),
                Err(error) => {
                    tracing::warn!(%error, target_index, "rewind: rewind_points.jsonl could not be rewritten");
                    let restored = files_note(&mut reverted_files);
                    return Ok(RewindResponse {
                        success: false,
                        target_prompt_index: target_index,
                        mode,
                        reverted_files,
                        clean_files: vec![],
                        conflicts,
                        prompt_text: None,
                        error: Some(format!(
                            "Rewind to prompt #{target_index} is incomplete: this session's saved file history \
                             (rewind_points.jsonl) could not be updated ({error}).{conversation_note}{restored} The \
                             saved file contents are kept; fix the cause and run the same rewind again."
                        )),
                        context_tokens: None,
                        not_restored: vec![],
                        head_moved: None,
                        unchecked: vec![],
                    });
                }
            }
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(killed) = self
            .killed_by_seam(crate::session::storage::rewind_crash_seam::Stage::AfterPointsRewrite)
        {
            return Ok(killed);
        }

        // Execute conversation rewind
        let mut prompt_text: Option<String> = None;
        if let Some(plan) = planned_conversation {
            let PlannedConversationRewind {
                mut conversation,
                mut replay_compaction_marker,
                prompt_text: planned_prompt_text,
                mut epoch,
            } = plan;
            prompt_text = planned_prompt_text;

            self.cancel_active_sampling_requests();
            self.cancel_pending_image_strips_for_rewind();
            let head_withheld = conversation
                .iter()
                .any(ConversationItem::project_files_withheld);
            #[cfg(test)]
            {
                let hold = self.compaction.idle.hold_rewind_before_write.take();
                if let Some((reached, release)) = hold {
                    let _ = reached.send(());
                    let _ = release.await;
                }
            }
            // The rewound history must be stored before the rewind can succeed (P111, Astra r4): it is persisted
            // first, with the disk acknowledged, and only then applied in memory, with the prompt index and the
            // compaction marker, in one step. A failure leaves the conversation as it was and keeps every snapshot,
            // like a partial file revert above, so the same rewind can be retried.
            // The write is refused when the history changed since the snapshot the plan was made from (an idle
            // compaction committed in between, say): it would cut a summary with the rule for an uncompacted history.
            // The rewind is then planned again from a new snapshot, and goes on only when that gives the conversation
            // the journal already names.
            let mut replans = 0;
            let saved = loop {
                let rewound = fuigo_chat_state::commands::RewoundConversation {
                    items: conversation,
                    prompt_index: target_index,
                    compaction_marker: replay_compaction_marker,
                };
                match self
                    .chat_state_handle
                    .replace_conversation_for_rewind(epoch, rewound)
                    .await
                {
                    Err(error)
                        if fuigo_chat_state::commands::HistoryMovedOn::is(&error)
                            && replans < REWIND_REPLANS =>
                    {
                        replans += 1;
                        tracing::info!(
                            target_index,
                            replans,
                            "rewind: the history moved on since the plan; planning again"
                        );
                        let again = match self.plan_conversation_rewind(target_index).await {
                            Ok(Ok(again)) => again,
                            Ok(Err(message)) => break Err(std::io::Error::other(message)),
                            Err(error) => break Err(std::io::Error::other(error.to_string())),
                        };
                        let same = crate::session::storage::ContentFingerprint::of_jsonl(
                            &again.conversation,
                        )
                        .ok()
                        .is_some_and(|fingerprint| Some(fingerprint) == planned_fingerprint);
                        if !same {
                            break Err(std::io::Error::other(
                                "the conversation changed while the rewind ran",
                            ));
                        }
                        conversation = again.conversation;
                        replay_compaction_marker = again.replay_compaction_marker;
                        epoch = again.epoch;
                    }
                    other => break other,
                }
            };
            if let Err(error) = saved {
                tracing::warn!(%error, target_index, "rewind: the rewound conversation could not be saved");
                // The rewind did not go through: rewind_points.jsonl gets back what it held (P146).
                let points_note = match points_kept.take() {
                    None => String::new(),
                    Some(undo) => match self.end_rewind_points_for_rewind(undo, true).await {
                        Ok(()) => String::new(),
                        Err(restore_error) => {
                            tracing::warn!(%restore_error, target_index, "rewind: rewind_points.jsonl was not put back");
                            format!(
                                " This session's saved file history (rewind_points.jsonl) could not be put back \
                                 either ({restore_error}); what it held is kept in rewind_points.jsonl.pre-rewind \
                                 in the session folder."
                            )
                        }
                    },
                };
                let restored = files_note(&mut reverted_files);
                return Ok(RewindResponse {
                    success: false,
                    target_prompt_index: target_index,
                    mode,
                    reverted_files,
                    clean_files: vec![],
                    conflicts,
                    prompt_text: None,
                    error: Some(format!(
                        "Rewind to prompt #{target_index} is incomplete: the rewound conversation could not be saved \
                         ({error}), so the conversation was not rewound.{restored} The saved file contents are kept; \
                         fix the cause and run the same rewind again.{points_note}"
                    )),
                    context_tokens: None,
                    not_restored: vec![],
                    head_moved: None,
                    unchecked: vec![],
                });
            }
            self.withheld_pending
                .set(head_withheld || !self.instructions_built_trusted.get());

            #[cfg(any(test, feature = "test-support"))]
            if let Some(killed) = self.killed_by_seam(
                crate::session::storage::rewind_crash_seam::Stage::AfterConversationSaved,
            ) {
                return Ok(killed);
            }

            // Store for edit-and-retry detection in the next prompt() call
            if let Ok(mut pending) = self.rewind_pending_prompt.lock() {
                *pending = prompt_text.clone();
            }
            // The prompt index, the prompt texts and the marker (recomputed by a cross-compaction replay, kept by a
            // standard truncation) were set with the write above, so nothing can land between them.
            self.compaction.density.take();
            self.finish_conversation_rewind(target_index, marker_created_at)
                .await;
        }

        // The rewind went through: the in-memory snapshots follow what rewind_points.jsonl now holds.
        if wants_file_revert {
            // All/FilesOnly: every file was reverted and the snapshots are now stale, so truncate them
            self.file_state_tracker.truncate_from(target_index).await;
        } else if wants_conversation_rewind {
            // ConversationOnly: files are untouched but the conversation is rewound.
            self.file_state_tracker
                .merge_and_remove_from(target_index)
                .await;
        }
        #[cfg(any(test, feature = "test-support"))]
        if let Some(killed) =
            self.killed_by_seam(crate::session::storage::rewind_crash_seam::Stage::BeforeCleanup)
        {
            return Ok(killed);
        }
        // Done: the durable copy kept during the rewind goes, and the rewind points locks are released.
        if let Some(undo) = points_kept.take() {
            self.end_kept_rewind_points(undo, target_index).await;
        }
        drop(rewind_points_lock);

        // The conversation shrank, so the footer's context usage must follow it rather than keep the pre-rewind value
        let context_tokens = if wants_conversation_rewind {
            Some(fuigo_chat_state::estimate_conversation_tokens(
                &self.chat_state_handle.get_conversation_for_model().await,
            ))
        } else {
            None
        };

        Ok(RewindResponse {
            success: true,
            target_prompt_index: target_index,
            mode,
            reverted_files,
            clean_files: vec![],
            conflicts,
            prompt_text,
            error: None,
            context_tokens,
            not_restored: shell.not_restored,
            head_moved: shell.head_moved,
            unchecked,
        })
    }

    /// Build the conversation a rewind to `target_index` leaves, without changing anything.
    ///
    /// `Ok(Err(message))` when it cannot be built: a rewind across a compaction whose checkpoint is missing or damaged.
    /// The caller then refuses the whole rewind before any file is touched.
    async fn plan_conversation_rewind(
        &self,
        target_index: usize,
    ) -> anyhow::Result<Result<PlannedConversationRewind, String>> {
        let session_dir = crate::session::persistence::session_dir(&self.session_info);
        let updates_path = session_dir.join("updates.jsonl");

        // The compaction marker, the prompt text and the conversation come from ONE actor read: a compaction committed
        // between two reads would have the summary cut with the rule for an uncompacted history.
        // Its epoch goes with the plan: the write is refused when the history changed after it.
        let (epoch, snapshot) = match self.chat_state_handle.snapshot_with_epoch().await {
            Some((epoch, snapshot)) => (epoch, Some(snapshot)),
            None => (0, None),
        };
        let prompt_text = snapshot
            .as_ref()
            .and_then(|snap| snap.prompt_texts.get(target_index).cloned());
        let needs_replay = Self::needs_compaction_replay(snapshot.as_ref());
        let mut conversation = snapshot.map(|snap| snap.conversation).unwrap_or_default();

        // Cross-compaction replay recomputes whether a compaction summary survives; `None` keeps the existing marker (standard truncation)
        let mut replay_compaction_marker: Option<Option<usize>> = None;

        if needs_replay {
            // Cross-compaction rewind: reconstruct the conversation from updates.jsonl
            // Run on the blocking pool since replay does synchronous file I/O (reading checkpoint files and scanning updates.jsonl)
            let replay_updates = updates_path.clone();
            let replay_session_dir = session_dir.clone();
            let replay_target = target_index;
            let replay_result = tokio::task::spawn_blocking(move || {
                crate::session::helpers::replay::replay_to_prompt(
                    &replay_updates,
                    &replay_session_dir,
                    replay_target,
                )
            })
            .await
            .map_err(|e| anyhow::anyhow!("spawn_blocking panicked: {e}"))?;
            match replay_result {
                Ok(replay_result) => {
                    tracing::info!(
                        target_index,
                        prompt_index_reached = replay_result.prompt_index_reached,
                        conversation_len = replay_result.conversation.len(),
                        "Cross-compaction rewind: conversation reconstructed via replay"
                    );
                    // The rebuilt conversation drops the summary unless a checkpoint survived
                    // Carry the recomputed marker to the snapshot restore so the stale value isn't reused
                    replay_compaction_marker = Some(replay_result.last_compaction_prompt_index);
                    // The replay result may or may not include the session preamble (System and User(user_info)):
                    // - Checkpoint loaded (target >= compaction_at): compacted_history already has the System and User prefix; use it directly
                    // - Raw updates (target < compaction_at): replay only accumulates user/agent turns from updates.jsonl
                    //   Prepend System and the original User(user_info) so the model sees the same preamble it originally saw
                    if matches!(
                        replay_result.conversation.first(),
                        Some(ConversationItem::System(_))
                    ) {
                        let live_head = match conversation.first() {
                            Some(ConversationItem::System(sys)) => Some(sys.content.to_string()),
                            _ => None,
                        };
                        conversation = replay_result.conversation;
                        if let Some(live_head) = live_head {
                            self.repair_legacy_browser_checkpoint_head(
                                &mut conversation,
                                &live_head,
                            )
                            .await;
                        }
                    } else {
                        // Keep System (index 0)
                        // Replace User(user_info) at index 1 with the original from the checkpoint if available, otherwise keep the current one
                        if let Some(ui0) = replay_result.original_user_info {
                            conversation.truncate(1); // keep System only
                            let mut head = ConversationItem::user(ui0);
                            if replay_result.original_head_withheld {
                                head.mark_project_files_withheld();
                            }
                            conversation.push(head);
                        } else {
                            conversation.truncate(2); // keep System + current user_info
                        }
                        conversation.extend(replay_result.conversation);
                    }
                }
                Err(e) => {
                    tracing::error!(
                        ?e,
                        target_index,
                        "Cross-compaction replay failed; rewind aborted"
                    );
                    // Do NOT fall back to truncation: the post-compaction conversation has wrong user-message counts
                    // Raw replay without a checkpoint produces an oversized conversation that will exceed the context window
                    // Return a clear error so the user can pick a prompt that does not need the unreadable checkpoint
                    // P172: replay fails only when the target's own base checkpoint is unreadable; the error names it,
                    // gives the prompt range it covers and the prompts that still work
                    return Ok(Err(format!(
                        "Cannot rewind to prompt #{target_index}: {e}. Nothing was changed: no file was \
                         reverted and the conversation was not rewound."
                    )));
                }
            }
        } else {
            // Standard rewind: truncate the in-memory conversation
            // "Rewind to N" means restoring the state from before prompt N ran, keeping prompts 0..N-1; target 0 keeps only the session preamble
            let keep_count = conversation_truncate_for_prompt(&conversation, target_index);
            conversation.truncate(keep_count);
        }

        Ok(Ok(PlannedConversationRewind {
            conversation,
            replay_compaction_marker,
            prompt_text,
            epoch,
        }))
    }

    /// A checkpoint saved by 1.0.35 while browsing holds the bare browsing body as its System item. Installing it would
    /// bring that head back, so it is replaced with the live head, under the same predicate and guard as the load repair.
    /// The guard checks the session's canonical head (its client override, else the agent's system prompt), never the
    /// live head: a session whose own head is the browsing body keeps its checkpoint head whatever memory block either
    /// carries.
    pub(super) async fn repair_legacy_browser_checkpoint_head(
        &self,
        conversation: &mut Vec<ConversationItem>,
        live_head: &str,
    ) {
        let Some(ConversationItem::System(sys)) = conversation.first() else {
            return;
        };
        if !crate::session::browser_mode::is_legacy_browser_head(&sys.content) {
            return;
        }
        let canonical = self
            .system_prompt_override
            .borrow()
            .clone()
            .unwrap_or_else(|| self.agent.borrow().system_prompt().to_owned());
        let allowed = crate::session::browser_mode::legacy_repair_allowed(
            &canonical,
            self.tool_context.cwd.as_path(),
            |defs| {
                let agent = self.agent.borrow();
                (
                    defs.iter()
                        .map(|def| agent.prompt_context_for_definition(def))
                        .collect(),
                    std::sync::Arc::clone(agent.tool_bridge()),
                )
            },
        )
        .await;
        if allowed {
            let _ = fuigo_chat_state::conversation_util::replace_or_insert_system_head(
                conversation,
                live_head,
            );
        }
    }

    /// The bookkeeping after the conversation was replaced by a rewind to `target_index`: compaction suppression, MCP
    /// failure reminders, the transcript's `RewindMarker`, the turn summary and recap, and the title-refresh watermark.
    async fn finish_conversation_rewind(&self, target_index: usize, marker_created_at: String) {
        // The conversation shrank: clear budget-based (size/schema) and stale per-turn suppression so compaction can run on the smaller context
        // Account-state suppression (credit/auth sets SUPPRESS_UNTIL_SUCCESS) isn't budget-related, so it persists until a successful model call
        if self
            .compaction
            .auto_compact_suppressed
            .load(std::sync::atomic::Ordering::Relaxed)
            != crate::session::compaction_config::SUPPRESS_UNTIL_SUCCESS
        {
            self.compaction.auto_compact_suppressed.store(
                crate::session::compaction_config::SUPPRESS_NONE,
                std::sync::atomic::Ordering::Relaxed,
            );
        }

        // The rewind may have dropped failed-server reminders with the truncated turns, so still-down servers must re-announce
        // See rearm_failed_server_announcements for why connected fingerprints stay latched
        self.rearm_failed_server_announcements().await;

        // A cached first-pass summary describes the conversation before the rewind, which a replayed branch can match
        // by text alone.
        self.abort_and_clear_prefire().await;

        // Append a RewindMarker to updates.jsonl so replay can handle a branched timeline (updates.jsonl is append-only)
        self.persist_fuigo_update_only(FuigoSessionUpdate::RewindMarker {
            target_prompt_index: target_index,
            created_at: marker_created_at,
        });

        // The turn summary and recap describe turns the rewind just removed
        // Abort in-flight side-calls and clear the persisted copies so session lists don't show stale work
        // Bumping the recap epoch stops an in-flight recap from committing (and re-persisting `last_recap`) after the clear below
        self.recap_epoch.set(self.recap_epoch.get().wrapping_add(1));
        self.abort_turn_summary();
        self.abort_title_refresh();
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::LastTurnSummary(None));
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::LastRecap(None));

        // Re-derive the AUTO title-refresh checkpoint from the shortened conversation
        // A rewind below a checkpoint re-opens refreshing, while one still past the window stays frozen
        // Persist it so the reopened state survives resume (unlike compaction, a rewind genuinely removes the turns those checkpoints described)
        // A manually-titled session stays frozen; reopening would only spawn side-calls the manual-title guard rejects anyway
        let session_dir = crate::session::persistence::session_dir(&self.session_info);
        if !crate::session::persistence::title_is_manual_in_dir(&session_dir) {
            let post_rewind_turns = crate::session::helpers::session_recap::main_turn_count(
                &self.chat_state_handle.get_conversation().await,
            );
            let idx =
                crate::session::helpers::session_summary::checkpoints_reached(post_rewind_turns);
            self.next_title_refresh_idx.set(idx);
            crate::session::helpers::session_summary::save_title_refresh_watermark(
                self.rebuild_spec.session_writer.as_ref(),
                idx,
            );
        }
    }

    /// `ConversationOnly` rewind-tracker bookkeeping: merge the discarded prompts' file effects (`>= target_index`) into the previous rewind point.
    /// That keeps `/rewind 0` able to undo all file changes.
    /// A new prompt at `target_index` then gets a fresh rewind point whose before-snapshots reflect current disk state.
    /// Files and the conversation are left untouched.
    ///
    /// Updates the in-memory tracker, then persists via a disk-authoritative merge.
    /// The merge means a lazily-unloaded or partial tracker can't truncate history off disk.
    /// No normalize_to_relative needed: per-turn persistence already normalized the on-disk points (turn.rs, before PersistenceMsg::RewindPoint).
    ///
    /// Shared by local `handle_rewind` (ConversationOnly) and the bridge-mode ConversationOnly path.
    /// The bridge path's conversation rewind lands server-side (SessionCommand::ReconcileRewindTracker).
    /// One acknowledged rewind_points request to the persistence actor (P146). Waiting is bounded while the request
    /// is still queued (`AckGate`): a request given up on never runs. Once started it runs to its end, which the
    /// storage bounds by the lock wait. A persistence actor that is gone is an error: the session's files are on disk
    /// and could no longer be kept in step.
    async fn rewind_points_request<T>(
        &self,
        what: &str,
        build: impl FnOnce(
            crate::session::persistence::AckGate,
            tokio::sync::oneshot::Sender<T>,
        ) -> PersistenceMsg,
    ) -> std::io::Result<T> {
        let gate = crate::session::persistence::AckGate::default();
        let (respond_to, mut reply) = tokio::sync::oneshot::channel();
        let stopped = || std::io::Error::other("session persistence has stopped");
        self.notifications
            .persistence_tx
            .send(build(gate.clone(), respond_to))
            .map_err(|_| stopped())?;
        match tokio::time::timeout(REWIND_POINTS_QUEUE_WAIT, &mut reply).await {
            Ok(result) => result.map_err(|_| stopped()),
            Err(_) if gate.abandon() => Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "session persistence did not get to {what} within {} s",
                    REWIND_POINTS_QUEUE_WAIT.as_secs()
                ),
            )),
            Err(_) => reply.await.map_err(|_| stopped()),
        }
    }

    /// Take the rewind points rewrite lock through the persistence actor (P146). A lock file that cannot be used at
    /// all gives an empty lock, and the rewrite then runs unlocked, as a rewrite always did then.
    async fn lock_rewind_points_for_rewind(
        &self,
    ) -> std::io::Result<crate::session::storage::RewindPointsRewriteLock> {
        self.rewind_points_request("lock rewind_points.jsonl", |gate, respond_to| {
            PersistenceMsg::LockRewindPointsRewrite { gate, respond_to }
        })
        .await?
    }

    /// The rewind's rewrite of `rewind_points.jsonl`, while it holds the rewrite lock; on success, what the file held
    /// and what was written. `rewound`: what the rewind left at the files it wrote, for the rows that stay (R-65 (1)).
    async fn rewrite_rewind_points_for_rewind(
        &self,
        rewrite: crate::session::storage::RewindPointsRewrite,
        rewound: Vec<fuigo_workspace::session::file_state::RewoundIdentity>,
        conversation: Option<crate::session::storage::RewindConversation>,
    ) -> std::io::Result<crate::session::storage::RewindPointsUndo> {
        self.rewind_points_request("rewrite rewind_points.jsonl", |gate, respond_to| {
            PersistenceMsg::RewriteRewindPointsAndAck {
                rewrite,
                rewound,
                conversation,
                gate,
                respond_to,
            }
        })
        .await?
    }

    /// Test seam (P164): the answer of a rewind of this session that the seam stops at `stage`, as if Fuigo were
    /// killed there. Nothing after it runs: no put-back, no cleanup.
    #[cfg(any(test, feature = "test-support"))]
    fn killed_by_seam(
        &self,
        stage: crate::session::storage::rewind_crash_seam::Stage,
    ) -> Option<RewindResponse> {
        crate::session::storage::rewind_crash_seam::fires(&self.session_info.id.0, stage).then(
            || RewindResponse {
                success: false,
                target_prompt_index: 0,
                mode: RewindMode::All,
                reverted_files: vec![],
                clean_files: vec![],
                conflicts: vec![],
                prompt_text: None,
                error: Some(format!("killed by the test seam at {stage:?}")),
                context_tokens: None,
                not_restored: vec![],
                head_moved: None,
                unchecked: vec![],
            },
        )
    }

    /// The rewind is done; `put_back`: it did not go through, so `rewind_points.jsonl` gets back what it held. The
    /// caller releases the rewrite lock afterwards, also when this gives up waiting.
    async fn end_rewind_points_for_rewind(
        &self,
        undo: crate::session::storage::RewindPointsUndo,
        put_back: bool,
    ) -> std::io::Result<()> {
        self.rewind_points_request(
            "finish the rewind of rewind_points.jsonl",
            |gate, respond_to| PersistenceMsg::EndRewindPointsAndAck {
                undo,
                put_back,
                gate,
                respond_to,
            },
        )
        .await?
    }

    /// A rewind whose rewrite of `rewind_points.jsonl` stands is done: its durable copy goes. If the End never ran (the
    /// persistence queue was stuck behind another process's lock and the request was abandoned), the copy is removed
    /// here: the rewrite lock is still held, so nobody else can be using it, and a copy left behind would refuse every
    /// later rewind over a rewind that did finish (P153). A failure here changes nothing the rewind did.
    async fn end_kept_rewind_points(
        &self,
        undo: crate::session::storage::RewindPointsUndo,
        target_index: usize,
    ) {
        let Err(error) = self.end_rewind_points_for_rewind(undo, false).await else {
            return;
        };
        tracing::warn!(%error, target_index, "rewind: rewind_points.jsonl.pre-rewind was not removed by the queue");
        let points = crate::session::persistence::session_dir(&self.session_info)
            .join("rewind_points.jsonl");
        // No-follow: a link at that path is removed as a link, a missing path is already done. The journal goes after
        // the copy (P164).
        let removed = match self.rebuild_spec.session_writer.as_ref() {
            Some(writer) => {
                crate::session::storage::jsonl::rewind_reconcile::remove_copy_then_journal(
                    writer, &points,
                )
            }
            None => Err(crate::session::storage::jsonl::no_writer_error(&points)),
        };
        if let Err(error) = removed {
            tracing::warn!(%error, target_index, path = %points.display(), "rewind: rewind_points.jsonl.pre-rewind could not be removed");
        }
    }

    pub(super) async fn merge_rewind_tracker_from(&self, target_index: usize) {
        self.file_state_tracker
            .merge_and_remove_from(target_index)
            .await;
        let _ = self
            .notifications
            .persistence_tx
            .send(PersistenceMsg::MergeRewindPointsFrom { target_index });
    }

    /// Out-of-band history repair (`fuigo/session/repair`) for a resident session.
    /// Runs `fuigo_chat_state::compaction_utils::repair_history` inside the chat-state actor, then flushes persistence.
    /// The flush means `chat_history.jsonl` is rewritten on disk before the caller sees success.
    ///
    /// Refused while a turn is in flight (in-flight tool calls legitimately await their results).
    /// The refusal is enforced inside the chat-state actor's command handler; the check below is just a fast path.
    /// See `ChatStateCommand::RepairHistory` for why a caller-side check alone would race turn start.
    pub(super) async fn handle_repair_history(
        &self,
        dry_run: bool,
    ) -> anyhow::Result<fuigo_chat_state::compaction_utils::HistoryRepairReport> {
        // Per-session flag, NOT `tool_context.is_turn_active`, which is the agent-wide coordinator flag shared by all sessions
        // Using it refuses repair of an idle session while any other session runs a turn, and another session's turn end could clear it mid-turn
        let turn_flag = self.session_turn_active.clone();
        if turn_flag.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!(fuigo_chat_state::commands::RepairHistoryBlocked);
        }

        let report = self
            .chat_state_handle
            .repair_history(dry_run, Some(turn_flag))
            .await
            .ok_or_else(|| anyhow::anyhow!("chat-state actor unavailable"))?
            .map_err(anyhow::Error::new)?;

        if report.changed() && !dry_run {
            // Flush barrier: success must mean the rewrite is on disk.
            let (flush_tx, flush_rx) = tokio::sync::oneshot::channel();
            if self
                .notifications
                .persistence_tx
                .send(PersistenceMsg::FlushAndAck {
                    respond_to: flush_tx,
                })
                .is_err()
                || !matches!(flush_rx.await, Ok(Ok(())))
            {
                anyhow::bail!("history repaired in memory but the persistence flush failed");
            }
            tracing::warn!(
                session_id = %self.session_info.id.0,
                duplicates_removed = report.duplicates_removed,
                stripped_tool_result_ids = ?report.stripped_tool_result_ids,
                synthetic_results_inserted = report.synthetic_results_inserted,
                "session history repaired"
            );
        }

        Ok(report)
    }
}

/// The conversation a rewind leaves, built by [`SessionActor::plan_conversation_rewind`] before anything changes.
struct PlannedConversationRewind {
    conversation: Vec<ConversationItem>,
    /// `Some(marker)` when a cross-compaction replay recomputed the compaction marker; `None` keeps the current one.
    replay_compaction_marker: Option<Option<usize>>,
    /// The text of the prompt at the target, to pre-fill the input.
    prompt_text: Option<String>,
    /// The chat-state mutation epoch of the snapshot the plan was made from.
    epoch: u64,
}

// ── F3 §3.3-§3.6: workspace tree snapshots of shell-made changes ───────────

/// How long the first tool waits for the start pass. Past it the prompt has no window ("unknown") and the pass
/// finishes in the background, filling the stat cache for the next one (F3 §8a).
const START_JOIN_BOUND: std::time::Duration = std::time::Duration::from_secs(3);
/// Tests wait longer (R-45 (d)): under a full suite's load a start pass can take over 3 s, and then no window is stored.
#[cfg(test)]
const TEST_START_JOIN_BOUND: std::time::Duration = std::time::Duration::from_secs(30);
/// Test hook: the sessions whose first tool waits only the production [`START_JOIN_BOUND`] (the forced-expiry test).
#[cfg(test)]
pub(crate) static PRODUCTION_START_JOIN: std::sync::Mutex<Vec<String>> =
    std::sync::Mutex::new(Vec::new());
/// How long a prompt's start and end wait to learn whether a background task is running (a local count, no client
/// round-trip). Past it the count is unknown: the start sets the flag and the end stores no window.
const TASK_LIST_BOUND: std::time::Duration = std::time::Duration::from_secs(2);
/// The "Not restored" list in a response is capped; the result block caps its own display.
const NOT_RESTORED_CAP: usize = 200;

/// Test hook: the sessions that take shell snapshots as if the feature's default were on, one entry per session id so
/// parallel tests do not share one. The config file and the environment still decide for every other session.
#[cfg(test)]
pub(crate) static SNAPSHOTS_ON: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Test hook: delays before a session's start pass (R8), one per session id so parallel tests do not share one.
#[cfg(test)]
pub(crate) static START_DELAY: std::sync::Mutex<Vec<(String, std::time::Duration)>> =
    std::sync::Mutex::new(Vec::new());

/// The words a user sees for why a session takes no snapshots.
pub(crate) fn shell_off_text(reason: DisabledReason) -> &'static str {
    match reason {
        DisabledReason::NotGit => "not a git repository",
        DisabledReason::NotLocal => "the files are on another machine",
        DisabledReason::Untrusted => "folder not trusted",
        DisabledReason::Slow => "snapshots took too long here",
        DisabledReason::StoreFull => "the snapshot store is full",
        DisabledReason::FeatureOff => "shell snapshots are off",
        DisabledReason::Headless => "shell snapshots are off in headless mode",
    }
}

fn skip_text(reason: SkipReason) -> &'static str {
    match reason {
        SkipReason::TooLarge => "too large",
        SkipReason::SecretName => "a secret or excluded name",
        SkipReason::Filtered => "a filtered file (LFS or encrypted)",
        SkipReason::Submodule => "a submodule",
        SkipReason::NestedRepo => "a nested repository",
        SkipReason::OverPathCap | SkipReason::OverByteCap => "too many changes in one turn",
        SkipReason::StoreFull => "the snapshot store is full",
        SkipReason::Unknown => "Fuigo could not tell what it held",
    }
}

/// A file-tool path in session coordinates (`a/b.rs`); `None` for a path outside the cwd.
fn session_key(path: &FlexiblePath, cwd: &std::path::Path) -> Option<String> {
    match path.try_to_relative(cwd) {
        FlexiblePath::Relative(rel) => Some(
            AsRef::<std::path::Path>::as_ref(&rel)
                .to_string_lossy()
                .replace('\\', "/"),
        ),
        FlexiblePath::Absolute(_) => None,
    }
}

/// The conflict type of a path whose state Fuigo could not read (R-23).
const STATE_UNKNOWN: &str = "state_unknown";

/// Why a file-tool revert left a path: a command made it, or a folder above it, a link.
const LINK_NOW: &str =
    "it or a folder in its path is now a link, so Fuigo does not write through it";

/// Why a file-tool revert left a path (R-42): it no longer holds what the tool's newest write left there.
const REPLACED: &str = "it is no longer the file Fuigo's tool left there (replaced, or now a link), so Fuigo does not \
                        write it";

/// The picker's note for a prompt whose window only partly knows it (R-42 (6), (7)).
const PARTLY_SAVED: &str = "some of that turn's changes were not saved";

/// R-71 (2): a file-tool restore staged as the file tools write (`LocalFs`): the temp beside the target is written and
/// synced, not yet renamed. The identity is the temp's, which the rename puts at the path, never a later look at it.
#[allow(
    clippy::disallowed_methods,
    reason = "rewind restore of a file-tool target (user content), as the file tool wrote it; not a session-folder write"
)]
async fn stage_restore(
    path: std::path::PathBuf,
    data: Vec<u8>,
) -> std::io::Result<(fuigo_config::fs_atomic::StagedReplacement, FileIdentity)> {
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let link = path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink());
        let staged = fuigo_config::write_through::stage_file_atomically_with(
            &path,
            &data,
            fuigo_config::write_through::NewFileMode::Default,
        )?;
        // A FIFO or device is written in place (no temp): unavailable, as for the tool's own write (R-65 (3)).
        let identity = match staged.temp_path().and_then(FileIdentity::of) {
            Some(FileIdentity::Object { dev, ino, .. }) => FileIdentity::Object { dev, ino, link },
            _ => FileIdentity::Unavailable,
        };
        Ok((staged, identity))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Test hook (Astra R5 H1): run right after a session's file-tool restore renamed its file into place.
#[cfg(test)]
pub(crate) static AFTER_RESTORE_WRITE: std::sync::Mutex<Vec<AfterRestoreWrite>> =
    std::sync::Mutex::new(Vec::new());

/// A session id and the hook run after each of its file-tool restores.
#[cfg(test)]
type AfterRestoreWrite = (String, fn(&std::path::Path));

#[cfg(test)]
fn after_restore_write(session: &str, path: &std::path::Path) {
    let hook = AFTER_RESTORE_WRITE
        .lock()
        .unwrap()
        .iter()
        .find(|(id, _)| id == session)
        .map(|(_, f)| *f);
    if let Some(f) = hook {
        f(path);
    }
}

/// Per file-tool target, what the newest file-tool write in `points` left there (R-42); `None` = a legacy record, or
/// an identity the backend could not report (R-55): both restore as 1.0.50.
fn file_tool_identities(points: &[RewindPoint]) -> HashMap<FlexiblePath, Option<FileIdentity>> {
    let mut newest: HashMap<FlexiblePath, (usize, Option<FileIdentity>)> = HashMap::new();
    for point in points {
        for (path, snap) in &point.file_snapshots {
            match newest.get(path) {
                Some((at, _)) if *at > point.prompt_index => {}
                _ => {
                    let known = snap.identity.filter(|i| *i != FileIdentity::Unavailable);
                    newest.insert(path.clone(), (point.prompt_index, known));
                }
            }
        }
    }
    newest.into_iter().map(|(p, (_, id))| (p, id)).collect()
}

/// Whether a file-tool revert may write or delete `path` (R-42): it still resolves to what the tool's newest write left
/// (`expected`), or it is absent (or a shell delete in `removed` runs first and removes it or a folder above it) and
/// no link is on its way down from `cwd`, so a recreated file lands inside the workspace. `None` = a legacy record,
/// restored as 1.0.50. `window_saw`: an undone window saw, and knew, a command change it after that write (R-55 (b),
/// R-65 (2)), or it holds exactly the bytes that write left and the record has a before-image (R-71 (1)).
fn identity_holds(
    expected: Option<FileIdentity>,
    path: &FlexiblePath,
    cwd: &std::path::Path,
    removed: &HashSet<&str>,
    window_saw: bool,
) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Some(key) = session_key(path, cwd) else {
        return false;
    };
    let on_the_way = || {
        key.match_indices('/')
            .map(|(i, _)| &key[..i])
            .chain(std::iter::once(key.as_str()))
    };
    let absent_and_no_link = || {
        for p in on_the_way() {
            if removed.contains(p) {
                return true;
            }
            match cwd.join(p).symlink_metadata() {
                Ok(m) if m.file_type().is_symlink() => return false,
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
                Err(_) => return false,
            }
        }
        false
    };
    if on_the_way().any(|p| removed.contains(p)) {
        return absent_and_no_link();
    }
    match FileIdentity::of(&cwd.join(&key)) {
        Some(FileIdentity::Absent) => absent_and_no_link(),
        // R-55 (b): a command replaced it and a window saw that (`git checkout`, `sed -i`): a regular file with no link
        // on its way down from `cwd` is restored, as in 1.0.50. Inode equality applies only where no window saw it.
        Some(FileIdentity::Object { link: false, .. }) if window_saw => {
            key.match_indices('/').all(|(i, _)| {
                cwd.join(&key[..i])
                    .symlink_metadata()
                    .is_ok_and(|m| !m.file_type().is_symlink())
            }) && cwd.join(&key).symlink_metadata().is_ok_and(|m| m.is_file())
        }
        now => expected != FileIdentity::Absent && now == Some(expected),
    }
}

/// Today's three conflict types; `None` = clean.
fn conflict_kind(now: bool, after: bool, same: bool) -> Option<&'static str> {
    if same {
        None
    } else if !now && after {
        Some("deleted_externally")
    } else if now && !after {
        Some("created_externally")
    } else {
        Some("modified_externally")
    }
}

fn short(id: &str) -> String {
    id.chars().take(7).collect()
}

/// The shell domain's part of one rewind (F3 §3.4), planned read-only before anything changes.
#[derive(Default)]
struct ShellRewindPlan {
    store: Option<Arc<ShellSnapshotStore>>,
    /// (Start tree, window start) -> session paths the tree holds, written back from it (that window holds the path's
    /// earliest capture).
    writes: BTreeMap<(String, chrono::DateTime<chrono::Utc>), Vec<String>>,
    /// The same for paths the tree proves absent: deleted, before any file-tool revert runs.
    deletes: BTreeMap<(String, chrono::DateTime<chrono::Utc>), Vec<String>>,
    /// Paths an undone window changed or skipped (`""` = its whole scope): a file-tool revert below one that is now a
    /// link fails.
    touched: HashSet<String>,
    /// Restore targets (either domain) whose newest after-state is a window's: its end mode and blob, `None` = absent.
    window_baselines: HashMap<String, TreeEntry>,
    /// Paths whose state at the start of an undone window differs from what the previous undone window that changed
    /// them left, with no file-tool write in between: changed outside Fuigo between those turns.
    discontinuous: HashSet<String>,
    /// Shell targets in `file_tool_baselines` that were clean at the check: the bytes the file tool left (`None` =
    /// absent).
    tool_expect: HashMap<String, Option<Vec<u8>>>,
    /// Paths found clean at the check, the only ones checked again right before they are deleted or written.
    clean: HashSet<String>,
    /// Shell restore targets whose newest after-state is a file tool's: today's content check.
    file_tool_baselines: Vec<String>,
    /// Paths an undone window changed without vouching for them (R-65 (2)): its start was Unknown, or it skipped the
    /// path, a folder above it or its whole scope at either end.
    unknown_seen: HashSet<String>,
    not_restored: Vec<NotRestoredFile>,
    head_moved: Option<HeadMoved>,
}

impl ShellRewindPlan {
    /// R-55 (b), R-65 (2): an undone window saw a command change `path` after the file tool's write, and knew the
    /// change.
    fn saw_known(&self, path: &FlexiblePath, cwd: &std::path::Path) -> bool {
        session_key(path, cwd).is_some_and(|k| {
            self.window_baselines.contains_key(&k) && !self.unknown_seen.contains(&k)
        })
    }

    /// Current raw bytes against each window baseline: `(clean, conflicts)`. A path whose state now or before the
    /// turn is Unknown (R-23) is a conflict.
    async fn window_conflicts(&self) -> anyhow::Result<(Vec<String>, Vec<RewindConflictInfo>)> {
        let unknown = self.not_restored.iter().map(|n| RewindConflictInfo {
            path: n.path.clone(),
            conflict_type: STATE_UNKNOWN.to_string(),
        });
        let Some(store) = &self.store else {
            return Ok((vec![], unknown.collect()));
        };
        let mut paths: Vec<String> = self.window_baselines.keys().cloned().collect();
        paths.sort();
        let now = store.hash_current(&paths).await?;
        let (mut clean, mut conflicts) = (Vec::new(), Vec::new());
        for (path, current) in paths.into_iter().zip(now) {
            let after = self.window_baselines[&path].as_ref();
            let kind = match &current {
                PathState::Unknown => Some(STATE_UNKNOWN),
                PathState::Absent => conflict_kind(false, after.is_some(), after.is_none()),
                // The mode too: an executable bit set outside Fuigo is a change.
                PathState::Present(mode, id) => conflict_kind(
                    true,
                    after.is_some(),
                    after.is_some_and(|(m, b)| m == mode && b == id),
                ),
            };
            match kind {
                None => clean.push(path),
                Some(kind) => conflicts.push(RewindConflictInfo {
                    path,
                    conflict_type: kind.to_string(),
                }),
            }
        }
        conflicts.extend(unknown);
        Ok((clean, conflicts))
    }

    /// Among `paths`, the ones found clean at the check that no longer hold what they held then (any error counts as
    /// changed).
    async fn changed_since_check(
        &self,
        paths: &[String],
        fs: &fuigo_workspace::file_system::AsyncFsWrapper,
        cwd: &std::path::Path,
    ) -> HashSet<String> {
        let mut changed = HashSet::new();
        let Some(store) = &self.store else {
            return changed;
        };
        let blobs: Vec<String> = paths
            .iter()
            .filter(|p| self.clean.contains(*p) && self.window_baselines.contains_key(*p))
            .cloned()
            .collect();
        match store.hash_current(&blobs).await {
            Ok(now) => {
                for (path, now) in blobs.into_iter().zip(now) {
                    let same = match (&now, &self.window_baselines[&path]) {
                        (PathState::Absent, None) => true,
                        (PathState::Present(mode, id), Some((m, b))) => mode == m && id == b,
                        _ => false,
                    };
                    if !same {
                        changed.insert(path);
                    }
                }
            }
            Err(_) => changed.extend(blobs),
        }
        for path in paths.iter().filter(|p| self.clean.contains(*p)) {
            let Some(expect) = self.tool_expect.get(path) else {
                continue;
            };
            let abs = FlexiblePath::Absolute(cwd.join(path));
            if fs.try_read_file(&abs).await.ok().as_ref() != Some(expect) {
                changed.insert(path.clone());
            }
        }
        changed
    }

    /// Take the delete targets in `changed` out of the plan: each is a not-restored line.
    fn keep_changed(&mut self, changed: &HashSet<String>) {
        if changed.is_empty() {
            return;
        }
        for paths in self.deletes.values_mut() {
            paths.retain(|p| !changed.contains(p));
        }
        let mut changed: Vec<&String> = changed.iter().collect();
        changed.sort();
        self.not_restored
            .extend(changed.into_iter().map(|path| NotRestoredFile {
                path: path.clone(),
                reason: snapshots::CHANGED_DURING_REWIND.to_owned(),
            }));
    }

    /// R-42 (2): a file-tool target whose path no longer holds what the tool's newest write left is not written or
    /// deleted: a not-restored line, and a conflict in the preview. The shell deletes run first, so a path they remove
    /// counts as absent.
    fn guard_identities(
        &mut self,
        files_to_revert: &mut HashMap<FlexiblePath, Option<String>>,
        identities: &HashMap<FlexiblePath, Option<FileIdentity>>,
        held: &HashSet<FlexiblePath>,
        cwd: &std::path::Path,
    ) {
        let removed: HashSet<&str> = self
            .deletes
            .values()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut replaced = Vec::new();
        files_to_revert.retain(|path, _| {
            let expected = identities.get(path).copied().flatten();
            let saw = self.saw_known(path, cwd) || held.contains(path);
            let holds = identity_holds(expected, path, cwd, &removed, saw);
            if !holds {
                replaced.push(session_key(path, cwd).unwrap_or_else(|| path.to_string()));
            }
            holds
        });
        if replaced.is_empty() {
            return;
        }
        for path in replaced {
            self.window_baselines.remove(&path);
            self.not_restored.push(NotRestoredFile {
                path,
                reason: REPLACED.to_owned(),
            });
        }
        self.not_restored.sort_by(|a, b| a.path.cmp(&b.path));
        self.not_restored.truncate(NOT_RESTORED_CAP);
    }

    /// Whether a file-tool revert of `path` would go through a link a shell window made or could not see (Fable): the
    /// path itself or a folder above it is a link now, and an undone window touched it.
    fn through_link(&self, path: &FlexiblePath, cwd: &std::path::Path) -> bool {
        if self.store.is_none() {
            return false;
        }
        let Some(key) = session_key(path, cwd) else {
            return false;
        };
        self.touched_links(&key, cwd).next().is_some()
    }

    /// The session path `key` and the folders above it that an undone window touched and that are links now.
    fn touched_links<'a>(
        &'a self,
        key: &'a str,
        cwd: &'a std::path::Path,
    ) -> impl Iterator<Item = &'a str> + 'a {
        key.match_indices('/')
            .map(|(i, _)| &key[..i])
            .chain(std::iter::once(key))
            .filter(move |p| {
                (self.touched.contains("") || self.touched.contains(*p))
                    && cwd
                        .join(p)
                        .symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_symlink())
            })
    }

    /// Put the planned paths back: the deletes (`writes == false`), or the writes. A failure is reported per path,
    /// never counted as reverted (DI-02).
    /// A delete the ctime guard refused, or a file that cannot go back over the folder that now holds files there, is
    /// Unknown (R-23): a not-restored line, not a failure.
    async fn restore(
        &mut self,
        writes: bool,
    ) -> Vec<(String, Result<Option<FileIdentity>, String>)> {
        let staged = self.stage(writes).await;
        self.commit(staged, None).await
    }

    /// [`Self::restore`] up to the renames (R-84 (1)): the deletes run, every write is staged.
    async fn stage(&self, writes: bool) -> Vec<StagedShell> {
        let Some(store) = &self.store else {
            return vec![];
        };
        let mut staged = Vec::new();
        for ((tree, started_at), paths) in if writes { &self.writes } else { &self.deletes } {
            staged.push((
                paths.clone(),
                store.stage_restore(tree, paths, *started_at).await,
            ));
        }
        staged
    }

    /// Rename what [`Self::stage`] staged into place, or with `refused` none of it, failing those paths with that.
    async fn commit(
        &mut self,
        staged: Vec<StagedShell>,
        refused: Option<String>,
    ) -> Vec<(String, Result<Option<FileIdentity>, String>)> {
        let (mut out, mut kept) = (Vec::new(), Vec::new());
        for (paths, staged) in staged {
            let committed = match staged {
                Ok(s) => s.commit(refused.clone()).await,
                Err(e) => Err(e),
            };
            match committed {
                Ok(results) => {
                    for (path, r) in results {
                        let cause = r.as_ref().err().map(|e| e.root_cause().to_string());
                        match r {
                            Err(_)
                                if cause.as_deref().is_some_and(|c| {
                                    c == snapshots::BEFORE_WINDOW
                                        || c == snapshots::NOW_A_FOLDER
                                        || c == snapshots::CHANGED_DURING_REWIND
                                }) =>
                            {
                                kept.push(NotRestoredFile {
                                    path,
                                    reason: cause.unwrap_or_default(),
                                })
                            }
                            r => out.push((
                                path,
                                r.map_err(|e| format!("could not restore it: {e:#}")),
                            )),
                        }
                    }
                }
                Err(e) => out.extend(
                    paths
                        .iter()
                        .map(|p| (p.clone(), Err(format!("could not restore it: {e:#}")))),
                ),
            }
        }
        self.not_restored.extend(kept);
        out
    }
}

/// A path's git mode and blob in a snapshot tree; `None` = absent.
type TreeEntry = Option<(u32, String)>;

/// One window's planned paths and their staged restore.
type StagedShell = (Vec<String>, anyhow::Result<snapshots::StagedRestore>);

/// Where a path's earliest capture in the undone prompts lives.
enum Earliest {
    FileTool,
    /// A window's start tree and start time.
    Tree(String, chrono::DateTime<chrono::Utc>),
}

impl SessionActor {
    /// R-71 (1), Fable R5: the targets in `tool_after` that now hold exactly those bytes. Replacing what such a path
    /// holds loses nothing, so a command that rewrote it with the same bytes (`git stash && git stash pop`, `sed -i`
    /// with no match) does not stop its restore; the regular-file and no-link checks still apply.
    async fn tool_bytes_held(
        &self,
        tool_after: &HashMap<FlexiblePath, String>,
    ) -> HashSet<FlexiblePath> {
        let mut held = HashSet::new();
        for (path, after) in tool_after {
            let now = self.tool_context.fs.try_read_to_string(path).await;
            if now.ok().flatten().as_ref() == Some(after) {
                held.insert(path.clone());
            }
        }
        held
    }

    /// Why this session takes no snapshots, before any git runs. Decision A22: on for the TUI and ACP, off for
    /// headless `-p` unless the key or env is set explicitly.
    fn shell_snapshots_off(&self) -> Option<DisabledReason> {
        let cfg = crate::config::load_effective_config()
            .ok()
            .and_then(|raw| crate::agent::config::Config::new_from_toml_cfg(&raw).ok())
            .unwrap_or_default();
        let feature = crate::agent::config::Feature::RewindShellSnapshots;
        let sources = cfg.feature_sources(feature);
        let explicit = sources.pin.is_some() || sources.env.is_some() || sources.config.is_some();
        let on = feature.resolve(sources).value;
        #[cfg(test)]
        let on = on
            || SNAPSHOTS_ON
                .lock()
                .unwrap()
                .iter()
                .any(|id| id.as_str() == &*self.session_info.id.0);
        if !on {
            Some(DisabledReason::FeatureOff)
        } else if self.attach_non_interactive.get() && !explicit {
            Some(DisabledReason::Headless)
        } else if self.workspace_ops.is_proxy() || self.commands_on_client {
            Some(DisabledReason::NotLocal)
        } else {
            None
        }
    }

    /// The session's store, opened on first use; `Err` = why there is none.
    async fn shell_store(&self) -> Result<Arc<ShellSnapshotStore>, DisabledReason> {
        let mut s = self.file_state_tracker.shell_snapshots().lock().await;
        if let Some(opened) = &s.store {
            return opened.clone();
        }
        let opened = match self.shell_snapshots_off() {
            Some(reason) => Err(reason),
            None => ShellSnapshotStore::open(
                &crate::session::persistence::session_dir(&self.session_info),
                self.tool_context.cwd.as_path(),
            )
            .await
            .map(Arc::new),
        };
        if let Err(reason) = &opened {
            tracing::info!(?reason, "shell snapshots are off for this session");
        }
        s.store = Some(opened.clone());
        opened
    }

    /// The store to read windows a prompt already recorded. The feature switch (and its headless default) only stops
    /// new snapshots: a session that took some while it was on still reads them to rewind. Opened per call and never
    /// cached, so no new snapshot is taken.
    async fn shell_read_store(&self) -> Result<Arc<ShellSnapshotStore>, DisabledReason> {
        match self.shell_store().await {
            Err(DisabledReason::FeatureOff | DisabledReason::Headless) => ShellSnapshotStore::open(
                &crate::session::persistence::session_dir(&self.session_info),
                self.tool_context.cwd.as_path(),
            )
            .await
            .map(Arc::new),
            other => other,
        }
    }

    /// Prompt start (F3 §3.3): clear the flag and spawn the start pass, concurrent with prompt assembly and the first
    /// model call.
    pub(super) async fn shell_snapshot_begin(&self) {
        // A background task already running may change files during this prompt (Grok H2).
        let tasks_running = self.live_tasks().await != Some(0);
        {
            let mut s = self.file_state_tracker.shell_snapshots().lock().await;
            s.shell_ran = tasks_running;
            s.start = None;
        }
        let Ok(store) = self.shell_store().await else {
            return;
        };
        if store.disabled().await.is_some() {
            return;
        }
        #[cfg(test)]
        let delay = START_DELAY
            .lock()
            .unwrap()
            .iter()
            .find(|(id, _)| id.as_str() == &*self.session_info.id.0)
            .map(|(_, d)| *d);
        let mut s = self.file_state_tracker.shell_snapshots().lock().await;
        // A pass is never aborted; any still running is awaited first (the store also serialises its passes).
        let prior: Vec<_> = s
            .pending_start
            .take()
            .map(|(_, h)| h)
            .into_iter()
            .chain(s.pending_end.take())
            .collect();
        let started_at = chrono::Utc::now();
        let handle = tokio::spawn(async move {
            for h in prior {
                let _ = h.await;
            }
            #[cfg(test)]
            if let Some(d) = delay {
                tokio::time::sleep(d).await;
            }
            store.snapshot().await
        });
        s.pending_start = Some((started_at, handle));
    }

    /// Before any tool of the prompt runs (F3 §3.3), so the start tree predates every change. A no-op after the first
    /// batch, and in the normal case (the pass finished during the model call).
    pub(super) async fn shell_snapshot_join(&self) {
        let pending = self
            .file_state_tracker
            .shell_snapshots()
            .lock()
            .await
            .pending_start
            .take();
        let Some((started_at, mut handle)) = pending else {
            return;
        };
        #[cfg(not(test))]
        let bound = START_JOIN_BOUND;
        #[cfg(test)]
        let bound = if PRODUCTION_START_JOIN
            .lock()
            .unwrap()
            .iter()
            .any(|id| id.as_str() == &*self.session_info.id.0)
        {
            START_JOIN_BOUND
        } else {
            TEST_START_JOIN_BOUND
        };
        let joined = tokio::time::timeout(bound, &mut handle).await;
        let mut s = self.file_state_tracker.shell_snapshots().lock().await;
        match joined {
            Ok(Ok(Ok(outcome))) => s.start = Some((started_at, outcome)),
            Ok(Ok(Err(error))) => {
                tracing::info!(%error, "shell snapshot: start pass failed; this prompt has no window")
            }
            Ok(Err(error)) => tracing::warn!(%error, "shell snapshot: start pass did not finish"),
            Err(_) => {
                tracing::info!(
                    "shell snapshot: start pass past its bound; it finishes in the background"
                );
                s.pending_end = Some(handle);
            }
        }
    }

    /// Background tasks not yet completed, from local state (no client round-trip); `None` = cannot tell.
    async fn live_tasks(&self) -> Option<usize> {
        tokio::time::timeout(TASK_LIST_BOUND, self.tool_bridge_handle().live_task_count())
            .await
            .ok()
            .flatten()
    }

    /// Whether a resolved call makes the prompt's shell window count (F3 §3.3, R-23): a command, an MCP tool, a
    /// subagent or a background-task start. A command hook counts once it has run ([`Self::ran_command_hook`],
    /// [`Self::command_hook_matches`]).
    pub(super) fn is_shell_class_call(&self, resolved_tool_name: &str) -> bool {
        use fuigo_tools::types::tool::ToolKind;
        let kind = self
            .agent
            .borrow()
            .tool_bridge()
            .tool_kind(resolved_tool_name);
        matches!(
            kind,
            Some(
                ToolKind::Execute
                    | ToolKind::Task
                    | ToolKind::Workflow
                    | ToolKind::Monitor
                    | ToolKind::UseTool
            )
        ) || fuigo_tools::is_task_tool_id(resolved_tool_name)
            || crate::session::mcp_servers::parse_mcp_tool_name(resolved_tool_name).is_some()
    }

    /// Whether an enabled command-type hook for `event` passes `f` (R-23: only a command hook runs a command here).
    fn any_command_hook(
        &self,
        event: fuigo_hooks::event::HookEventName,
        f: impl Fn(&fuigo_hooks::config::HookSpec) -> bool,
    ) -> bool {
        let Some(registry) = self.hook_registry.borrow().clone() else {
            return false;
        };
        let disabled = fuigo_hooks::trust::DisabledHooks::load();
        registry
            .hooks_for_canonical(event.canonical())
            .into_iter()
            .any(|s| {
                s.handler_type == fuigo_hooks::config::HandlerType::Command
                    && !disabled.blocks(s)
                    && f(s)
            })
    }

    /// Whether a dispatch of `event` ran a command hook: a result other than a skip, from a command-type hook.
    pub(super) fn ran_command_hook<'r>(
        &self,
        event: fuigo_hooks::event::HookEventName,
        results: impl IntoIterator<Item = &'r fuigo_hooks::result::HookRunResult>,
    ) -> bool {
        use fuigo_hooks::result::HookRunResult as R;
        let ran: Vec<&String> = results
            .into_iter()
            .filter_map(|r| match r {
                R::Skipped { .. } => None,
                R::Success { hook_name, .. }
                | R::Blocked { hook_name, .. }
                | R::Failed { hook_name, .. } => Some(hook_name),
            })
            .collect();
        !ran.is_empty() && self.any_command_hook(event, |s| ran.contains(&&s.name))
    }

    /// Whether a command hook for `event` matches `tool`; asked right after that event's hooks were dispatched.
    pub(super) fn command_hook_matches(
        &self,
        event: fuigo_hooks::event::HookEventName,
        tool: &str,
    ) -> bool {
        self.any_command_hook(event, |s| {
            fuigo_hooks::matcher::matcher_allows(s.matcher.as_ref(), Some(tool))
        })
    }

    /// Set the P-29 flag for the running prompt (even when snapshots are off).
    pub(super) async fn note_shell_ran(&self) {
        self.file_state_tracker
            .shell_snapshots()
            .lock()
            .await
            .shell_ran = true;
    }

    /// Prompt end (F3 §3.3), before the prompt's row is persisted: with a shell-class tool in the prompt the end pass
    /// is awaited, so the row carries the whole window. Without one the start tree is dropped: file-tool before-images
    /// already cover the prompt. A window is stored only when its end pass returns a tree; with a background task still
    /// running (or unknown) none is, and the prompt is marked unknown (R-23).
    pub(super) async fn shell_snapshot_end(&self, prompt_index: usize) {
        // Fable R4 M2: only a command hook ran, so no tool joined the start pass: it is joined now, and the prompt keeps
        // a window of what changed inside it.
        let only_hooks = {
            let s = self.file_state_tracker.shell_snapshots().lock().await;
            s.start.is_none() && s.pending_start.is_some() && !s.shell_ran && s.hook_ran_in_turn
        };
        if only_hooks {
            self.shell_snapshot_join().await;
        }
        let (start, shell_ran, hooks_ran) = {
            let mut s = self.file_state_tracker.shell_snapshots().lock().await;
            if let Some((_, h)) = s.pending_start.take() {
                // No tool ran, so nothing joined it: it finishes in the background.
                s.pending_end = Some(h);
            }
            // R-42 (6), R-45 (b): a command hook that ran in this prompt or since the last end, on any event, ran a
            // command outside the tools, so the prompt is only partly known. R-55 (c): the prompt is over.
            let between = std::mem::take(&mut s.hook_ran);
            let in_turn = std::mem::take(&mut s.hook_ran_in_turn);
            s.turn_open = false;
            (
                s.start.take(),
                std::mem::take(&mut s.shell_ran) || in_turn,
                between || in_turn,
            )
        };
        if !shell_ran {
            // Fable R5 M2: a hook between prompts ran before this prompt's start pass, so no window here holds what it
            // changed: the prompt is marked, with no window.
            if hooks_ran {
                self.file_state_tracker
                    .set_shell_window(prompt_index, None, true, true)
                    .await;
            }
            return;
        }
        let tasks_running = self.live_tasks().await != Some(0);
        let window = match (self.shell_store().await, start) {
            (Ok(store), Some((started_at, start))) if !tasks_running => {
                let scope = store.scope().to_owned();
                // Spawned and awaited: dropping this future (a cancelled turn) never cuts a pass short.
                let end = tokio::spawn(async move { store.snapshot().await }).await;
                let end: Option<SnapshotOutcome> = match end {
                    Ok(Ok(outcome)) => Some(outcome),
                    Ok(Err(error)) => {
                        tracing::info!(%error, "shell snapshot: end pass failed; this prompt's shell changes are unknown");
                        None
                    }
                    Err(error) => {
                        tracing::warn!(%error, "shell snapshot: end pass did not finish");
                        None
                    }
                };
                end.map(|e| {
                    snapshots::shell_window(
                        &start,
                        started_at,
                        Some((&e, chrono::Utc::now())),
                        &scope,
                    )
                })
            }
            _ => None,
        };
        // R-42 (7): a window that skipped a path only partly knows the prompt.
        let partial = hooks_ran || window.as_ref().is_some_and(|w| !w.skipped.is_empty());
        self.file_state_tracker
            .set_shell_window(prompt_index, window, true, partial)
            .await;
    }

    /// Why a prompt that ran a command has no window, for the picker and the confirm text.
    async fn shell_unknown_reason(&self) -> String {
        let opened = self
            .file_state_tracker
            .shell_snapshots()
            .lock()
            .await
            .store
            .clone();
        let reason = match opened {
            Some(Err(reason)) => Some(reason),
            Some(Ok(store)) => store.disabled().await,
            None => self.shell_snapshots_off(),
        };
        match reason {
            Some(reason) => shell_off_text(reason).to_owned(),
            None => "the snapshot of that turn did not finish".to_owned(),
        }
    }

    /// Files each prompt's windows changed, for the picker. Points loaded in memory only: the picker never loads saved
    /// file contents (shortcut: a resumed session shows no count until a rewind loads its points).
    async fn shell_change_counts(&self, metas: &[RewindPointMeta]) -> HashMap<usize, usize> {
        let mut counts = HashMap::new();
        if metas.iter().all(|m| m.num_shell_windows == 0) {
            return counts;
        }
        let Ok(store) = self.shell_read_store().await else {
            return counts;
        };
        for meta in metas.iter().filter(|m| m.num_shell_windows > 0) {
            let Some(point) = self
                .file_state_tracker
                .get_rewind_point(meta.prompt_index)
                .await
            else {
                continue;
            };
            let mut paths = HashSet::new();
            for w in point
                .shell_windows
                .iter()
                .filter(|w| w.scope == store.scope())
            {
                if let Ok(changes) = store.changed(w).await {
                    paths.extend(changes.into_iter().map(|c| c.path));
                }
            }
            counts.insert(meta.prompt_index, paths.len());
        }
        counts
    }

    /// Plan the shell domain of a rewind to `target_index` (F3 §3.4 steps 1-2). Per path the earliest capture wins: a
    /// window's start against a file-tool before-image; a window wins a tie, because it starts before any tool of its
    /// prompt. A path the window wins leaves `files_to_revert`. Nothing changes on disk. `Err` = a window it undoes
    /// cannot be read, so the rewind is refused before anything changes (R-23).
    /// Known limit (F3 §3.5): a command that moves an unsaved file onto a saved name gets the saved name's earlier
    /// content back; the moved file does not come back under its old name.
    async fn plan_shell_rewind(
        &self,
        all_points: &[RewindPoint],
        target_index: usize,
        files_to_revert: &mut HashMap<FlexiblePath, Option<String>>,
        identities: &HashMap<FlexiblePath, Option<FileIdentity>>,
    ) -> Result<ShellRewindPlan, String> {
        let mut plan = ShellRewindPlan::default();
        let undone: Vec<&RewindPoint> = all_points
            .iter()
            .filter(|p| p.prompt_index >= target_index)
            .collect();
        let mut windows: Vec<_> = undone.iter().flat_map(|p| &p.shell_windows).collect();
        if windows.is_empty() {
            return Ok(plan);
        }
        windows.sort_by_key(|w| w.started_at);
        let store = self.shell_read_store().await.map_err(|reason| {
            format!(
                "its shell snapshots cannot be read here ({})",
                shell_off_text(reason)
            )
        })?;
        let cwd = self.tool_context.cwd.as_path();

        let mut earliest: HashMap<String, (chrono::DateTime<chrono::Utc>, Earliest)> =
            HashMap::new();
        // Path -> (when, window end mode and blob or `None` for a file tool's after-state).
        let mut newest: HashMap<String, (chrono::DateTime<chrono::Utc>, Option<TreeEntry>)> =
            HashMap::new();
        // Path -> (when, what the latest undone window that changed it left there).
        let mut left: HashMap<String, (chrono::DateTime<chrono::Utc>, TreeEntry)> = HashMap::new();
        // When each file-tool write left its after-state, per session path.
        let mut tool_writes: HashMap<String, Vec<chrono::DateTime<chrono::Utc>>> = HashMap::new();
        for point in all_points {
            for (path, snap) in &point.after_snapshots {
                if let Some(key) = session_key(path, cwd) {
                    tool_writes.entry(key).or_default().push(snap.captured_at);
                }
            }
        }
        // Path -> its earliest skip or Unknown start in an undone window (`""` = a whole scope).
        let mut skipped: HashMap<String, (chrono::DateTime<chrono::Utc>, SkipReason)> =
            HashMap::new();
        // Paths only an end pass skipped: that window read their start, but what they held after it is unknown, so
        // they block only a later window's capture.
        let mut end_skips: HashMap<String, (chrono::DateTime<chrono::Utc>, SkipReason)> =
            HashMap::new();
        for w in &windows {
            for s in &w.skipped {
                plan.touched.insert(s.path.clone());
                if s.end_only {
                    end_skips
                        .entry(s.path.clone())
                        .or_insert((w.started_at, s.reason));
                } else {
                    skipped
                        .entry(s.path.clone())
                        .or_insert((w.started_at, s.reason));
                }
            }
            let (Some(ended_at), Some(_)) = (w.ended_at, &w.end_tree) else {
                return Err("a turn's shell snapshot did not finish".to_owned());
            };
            if w.scope != store.scope() {
                return Err(format!(
                    "its shell snapshots were taken in another folder ({})",
                    if w.scope.is_empty() {
                        "the repository root"
                    } else {
                        &w.scope
                    }
                ));
            }
            let changes = store
                .changed(w)
                .await
                .map_err(|e| format!("a turn's shell changes cannot be read ({e:#})"))?;
            for c in changes {
                plan.touched.insert(c.path.clone());
                let skipped_here = w.skipped.iter().any(|s| {
                    s.path.is_empty()
                        || c.path == s.path
                        || c.path
                            .strip_prefix(s.path.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                });
                if c.unknown.is_some() || skipped_here {
                    plan.unknown_seen.insert(c.path.clone());
                } else if let Some((left_at, left_state)) = left.get(&c.path)
                    && *left_state != c.before
                    && !tool_writes
                        .get(&c.path)
                        .is_some_and(|at| at.iter().any(|t| *left_at <= *t && *t <= w.started_at))
                {
                    plan.discontinuous.insert(c.path.clone());
                }
                left.insert(c.path.clone(), (ended_at, c.after.clone()));
                if let Some(reason) = c.unknown {
                    skipped
                        .entry(c.path.clone())
                        .or_insert((w.started_at, reason));
                }
                earliest.entry(c.path.clone()).or_insert((
                    w.started_at,
                    Earliest::Tree(w.start_tree.clone(), w.started_at),
                ));
                let after = c.after;
                match newest.get(&c.path) {
                    Some((at, _)) if *at > ended_at => {}
                    _ => {
                        newest.insert(c.path, (ended_at, Some(after)));
                    }
                }
            }
        }
        plan.touched.extend(skipped.keys().cloned());
        for point in &undone {
            for (path, snap) in &point.file_snapshots {
                let Some(key) = session_key(path, cwd) else {
                    continue;
                };
                match earliest.get(&key) {
                    // A window wins a tie: it starts before any tool of its prompt.
                    Some((at, _)) if *at <= snap.captured_at => {}
                    _ => {
                        earliest.insert(key, (snap.captured_at, Earliest::FileTool));
                    }
                }
            }
        }
        // Astra H2: a skip at the path, at any folder above it or of the whole scope: a start-side one in an earlier or
        // the same window, an end-only one in an earlier window.
        let skip_of = |path: &str, at: chrono::DateTime<chrono::Utc>| -> Option<SkipReason> {
            std::iter::once("")
                .chain(path.match_indices('/').map(|(i, _)| &path[..i]))
                .chain(std::iter::once(path))
                .find_map(|p| {
                    let start = skipped.get(p).filter(|(skip_at, _)| *skip_at <= at);
                    let end = end_skips.get(p).filter(|(skip_at, _)| *skip_at < at);
                    start.or(end).map(|(_, reason)| *reason)
                })
        };
        // Astra H1: a file-tool capture inside a window is not the state before the turn when a command changed the
        // file first; the window's start tree is, even when the window's net diff omits the path. A path the tree holds
        // is restored from it (a path it does not hold keeps its file-tool image: absent, ignored and secret look alike
        // there, and the image is written only while the path holds what the tool left, R-42 (3)).
        let mut inside: HashMap<usize, Vec<String>> = HashMap::new();
        for (path, (at, source)) in &earliest {
            if matches!(source, Earliest::FileTool)
                && let Some(i) = windows
                    .iter()
                    .position(|w| w.started_at <= *at && w.ended_at.is_some_and(|end| *at <= end))
            {
                inside.entry(i).or_default().push(path.clone());
            }
        }
        for (i, paths) in inside {
            let w = windows[i];
            let held = store
                .tree_entries(&w.start_tree, &paths)
                .await
                .map_err(|e| format!("a turn's shell snapshot cannot be read ({e:#})"))?;
            for (path, entry) in paths.into_iter().zip(held) {
                if entry.is_some() && skip_of(&path, w.started_at).is_none() {
                    earliest.insert(
                        path,
                        (
                            w.started_at,
                            Earliest::Tree(w.start_tree.clone(), w.started_at),
                        ),
                    );
                }
            }
        }
        for point in all_points {
            for (path, snap) in &point.after_snapshots {
                let Some(key) = session_key(path, cwd) else {
                    continue;
                };
                match newest.get(&key) {
                    Some((at, _)) if *at >= snap.captured_at => {}
                    _ => {
                        newest.insert(key, (snap.captured_at, None));
                    }
                }
            }
        }

        let mut file_tool_keys: HashSet<String> = HashSet::new();
        let mut restores: BTreeMap<(String, chrono::DateTime<chrono::Utc>), Vec<String>> =
            BTreeMap::new();
        for (path, (at, source)) in earliest {
            match source {
                Earliest::FileTool => {
                    file_tool_keys.insert(path);
                }
                Earliest::Tree(tree, started_at) => {
                    files_to_revert.retain(|k, _| session_key(k, cwd).as_deref() != Some(&path));
                    // Unknown before the turn (R-23): never a target (a later file-tool image is not the state before
                    // the turn either), never a silent success.
                    if let Some(reason) = skip_of(&path, at) {
                        plan.not_restored.push(NotRestoredFile {
                            path,
                            reason: skip_text(reason).to_owned(),
                        });
                        continue;
                    }
                    restores.entry((tree, started_at)).or_default().push(path);
                }
            }
        }
        // Writes and deletes run in separate phases around the file-tool reverts.
        let mut blobs: Vec<(String, String)> = Vec::new();
        for (key, mut paths) in restores {
            paths.sort();
            let held = store
                .tree_entries(&key.0, &paths)
                .await
                .map_err(|e| format!("a turn's shell snapshot cannot be read ({e:#})"))?;
            for (path, entry) in paths.into_iter().zip(held) {
                let phase = if let Some((_, blob)) = entry {
                    blobs.push((path.clone(), blob));
                    &mut plan.writes
                } else {
                    &mut plan.deletes
                };
                phase.entry(key.clone()).or_default().push(path);
            }
        }
        // Every saved copy a write needs is checked before anything is deleted: a copy gone from the object store
        // (pruned by git maintenance) would otherwise be found only after the deletes ran.
        let missing = store
            .missing_objects(blobs.iter().map(|(_, b)| b.as_str()))
            .await
            .map_err(|e| format!("a turn's shell snapshot cannot be read ({e:#})"))?;
        if let Some((path, _)) = blobs.iter().find(|(_, b)| missing.contains(b)) {
            return Err(format!(
                "the saved copy of {path} from before those turns is gone from the snapshot store"
            ));
        }
        let shell_keys: HashSet<&String> = plan
            .writes
            .values()
            .chain(plan.deletes.values())
            .flatten()
            .collect();
        for (path, (_, baseline)) in &newest {
            let target = shell_keys.contains(path) || file_tool_keys.contains(path);
            match baseline {
                Some(blob) if target => {
                    plan.window_baselines.insert(path.clone(), blob.clone());
                }
                None if shell_keys.contains(path) => plan.file_tool_baselines.push(path.clone()),
                _ => {}
            }
        }
        plan.file_tool_baselines.sort();
        // Skipped paths no file-tool image covers stay as they are.
        for (path, (_, reason)) in skipped.into_iter().chain(end_skips) {
            if !file_tool_keys.contains(&path)
                && !shell_keys.contains(&path)
                && !plan.not_restored.iter().any(|n| n.path == path)
            {
                plan.not_restored.push(NotRestoredFile {
                    path,
                    reason: skip_text(reason).to_owned(),
                });
            }
        }
        // A file-tool revert never writes through a link an undone window touched (Fable, Astra R3 H1): a legacy target
        // that is such a link, or is below one no shell delete removes first, is Unknown, a not-restored line. An
        // identity decides the rest (R-42), so the user's own links keep working.
        let removed: HashSet<&str> = plan
            .deletes
            .values()
            .flatten()
            .map(String::as_str)
            .collect();
        let mut linked = Vec::new();
        files_to_revert.retain(|k, _| {
            let Some(key) = session_key(k, cwd) else {
                return true;
            };
            if identities.get(k).copied().flatten().is_none()
                && plan.touched_links(&key, cwd).any(|l| !removed.contains(l))
            {
                linked.push(key);
                return false;
            }
            true
        });
        // Its window baseline goes too: the preview lists it once, as a conflict.
        for path in &linked {
            plan.window_baselines.remove(path);
        }
        plan.not_restored
            .extend(linked.into_iter().map(|path| NotRestoredFile {
                path,
                reason: LINK_NOW.to_owned(),
            }));
        plan.not_restored.sort_by(|a, b| a.path.cmp(&b.path));
        plan.not_restored.truncate(NOT_RESTORED_CAP);

        // HEAD is never restored; the result says when a command moved it.
        let first = windows.first().and_then(|w| w.head_before.clone());
        let last = windows
            .iter()
            .rev()
            .find(|w| w.end_tree.is_some())
            .and_then(|w| w.head_after.clone());
        if windows
            .iter()
            .any(|w| w.end_tree.is_some() && w.head_before != w.head_after)
            && let (Some(from), Some(to)) = (first, last)
            && from != to
        {
            plan.head_moved = Some(HeadMoved {
                from: short(&from),
                to: short(&to),
            });
        }
        plan.store = Some(store);
        Ok(plan)
    }
}

#[cfg(test)]
#[path = "tests/rewind_shell_tests.rs"]
mod rewind_shell_tests;
