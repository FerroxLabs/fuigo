//! Action commands for the HunkTrackerActor.
//!
//! These methods handle accept/reject actions on hunks.
//!
//! # Invariants
//!
//! Hunks only exist for files where both baseline and current content are
//! patchable (i.e., `FileContentState::Full` or `FileContentState::Missing`
//! for creation/deletion). Files with `Binary` or `TooLarge` content states
//! have their hunks cleared by `recompute_hunks()`.
//!
//! This means action handlers should never encounter a non-patchable state
//! when processing a hunk. The guards in these methods are defensive fallbacks
//! that silently skip non-patchable states rather than panic.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::diff::{hunks_match_content, patch_lines, split_lines};
use crate::events::{HunkEvent, HunkRemovalReason};
use crate::reject_writer::RejectWrite;
use crate::types::{
    Hunk, HunkAction, HunkActionError, HunkId, HunkLineInfo, HunkSource, RejectConflict,
    content_hash,
};

use super::HunkTrackerActor;
use super::file_utils::read_file_bounded;
use super::state::{FileContentState, FileHunkState, PreAgent};

/// What a reject over several files left undone.
#[derive(Default)]
struct Undone {
    conflicts: Vec<RejectConflict>,
    unknown_base: Vec<PathBuf>,
    failures: Vec<(PathBuf, String)>,
}

impl Undone {
    /// Note why `path` was left alone, so the other files still go on.
    fn add(&mut self, path: &Path, error: HunkActionError) {
        match error {
            HunkActionError::Refused {
                conflicts,
                unknown_base,
                ..
            } => {
                self.conflicts.extend(conflicts);
                self.unknown_base.extend(unknown_base);
            }
            other => self.failures.push((path.to_path_buf(), other.to_string())),
        }
    }

    /// `Ok` only when every file was done.
    fn finish(self, affected: Vec<HunkId>) -> Result<Vec<HunkId>, HunkActionError> {
        let Undone {
            conflicts,
            unknown_base,
            failures,
        } = self;
        if !failures.is_empty() {
            Err(HunkActionError::Failed {
                failures,
                conflicts,
                unknown_base,
                affected,
            })
        } else if !conflicts.is_empty() || !unknown_base.is_empty() {
            Err(HunkActionError::Refused {
                conflicts,
                unknown_base,
                affected,
            })
        } else {
            Ok(affected)
        }
    }
}

impl HunkTrackerActor {
    /// Update session stats when a hunk is accepted or rejected.
    fn update_session_stats(&mut self, line_info: &HunkLineInfo, accepted: bool) {
        let lines_added = line_info.new_count;
        let lines_removed = line_info.old_count;

        if accepted {
            self.session_stats.accepted_hunks = self.session_stats.accepted_hunks.saturating_add(1);
            self.session_stats.accepted_lines_added = self
                .session_stats
                .accepted_lines_added
                .saturating_add(lines_added);
            self.session_stats.accepted_lines_removed = self
                .session_stats
                .accepted_lines_removed
                .saturating_add(lines_removed);
        } else {
            self.session_stats.rejected_hunks = self.session_stats.rejected_hunks.saturating_add(1);
            self.session_stats.rejected_lines_added = self
                .session_stats
                .rejected_lines_added
                .saturating_add(lines_added);
            self.session_stats.rejected_lines_removed = self
                .session_stats
                .rejected_lines_removed
                .saturating_add(lines_removed);
        }
    }

    /// Remove a hunk from turn_index based on its source.
    fn remove_from_turn_index(&mut self, hunk_id: &HunkId, source: &HunkSource) {
        if let Some(prompt_index) = source.prompt_index()
            && let Some(set) = self.turn_index.get_mut(&prompt_index)
        {
            set.remove(hunk_id);
        }
    }

    /// Apply action (accept/reject) to a specific hunk.
    pub(super) async fn apply_hunk_action(
        &mut self,
        hunk_id: &HunkId,
        action: HunkAction,
    ) -> Result<(), HunkActionError> {
        // Find which file contains this hunk and capture the full hunk data
        let hunk_info = self.file_states.iter().find_map(|(path, state)| {
            state
                .hunks
                .iter()
                .find(|h| &h.id == hunk_id)
                .map(|h| (path.clone(), h.clone()))
        });

        let Some((path, hunk)) = hunk_info else {
            return Err(HunkActionError::HunkNotFound(hunk_id.clone()));
        };

        let accepted = matches!(action, HunkAction::Accept);
        match action {
            HunkAction::Accept => self.accept_hunk(&path, &hunk).await?,
            HunkAction::Reject => {
                self.reject_hunks_batch(&path, std::slice::from_ref(&hunk), false)
                    .await?
            }
        }

        // Count it only once it is done: a refused reject changes nothing.
        self.update_session_stats(&hunk.line_info, accepted);
        self.remove_from_turn_index(hunk_id, &hunk.source);
        Ok(())
    }

    /// Accept a single hunk: patch baseline to include this hunk's changes.
    async fn accept_hunk(&mut self, path: &Path, hunk: &Arc<Hunk>) -> Result<(), HunkActionError> {
        // Collect data and perform mutations, then send events afterward
        {
            let state = self.file_states.get_mut(path);
            let Some(state) = state else {
                return Ok(());
            };

            // Handle file creation case (no baseline)
            if matches!(state.baseline, FileContentState::Missing) {
                // File was created - accepting makes current the baseline for this hunk's lines
                // For a newly created file, accept just sets baseline = current
                state.baseline = state.current_content.clone();
                state.baseline_accepted = true;
                state.hunks.retain(|h| h.id != hunk.id);
            } else {
                // Patch baseline to include ONLY this hunk's changes
                if let FileContentState::Full(baseline) = &state.baseline {
                    let patched = patch_lines(
                        baseline,
                        hunk.line_info.old_start,
                        hunk.line_info.old_count,
                        &hunk.new_text,
                    );
                    state.baseline = FileContentState::Full(patched);
                }
                state.baseline_accepted = true;

                // Remove this hunk from the list
                state.hunks.retain(|h| h.id != hunk.id);
            }
        }

        // Send events after mutable borrow is released
        self.send_event(HunkEvent::HunkRemoved {
            path: path.to_path_buf(),
            hunk_id: hunk.id.clone(),
            reason: HunkRemovalReason::Accepted,
        });
        self.send_event(HunkEvent::BaselineUpdated {
            path: path.to_path_buf(),
        });

        self.shift_remaining(path, std::slice::from_ref(hunk), true);

        Ok(())
    }

    /// Apply action (accept/reject) to all hunks for a file.
    ///
    /// A reject covers the agent's hunks only, unless `all_sources` is set.
    pub(super) async fn apply_file_action(
        &mut self,
        path: &Path,
        action: HunkAction,
        all_sources: bool,
    ) -> Result<Vec<HunkId>, HunkActionError> {
        let Some(state) = self.file_states.get(path) else {
            return Ok(vec![]);
        };

        let hunks_to_process: Vec<Arc<Hunk>> = state.hunks.clone();

        if hunks_to_process.is_empty() {
            return Ok(vec![]);
        }

        self.apply_action_batch(
            &[(path.to_path_buf(), hunks_to_process)],
            action,
            all_sources,
        )
        .await
    }

    /// Apply action (accept/reject) to all hunks.
    ///
    /// A reject covers the agent's hunks only, unless `all_sources` is set.
    pub(super) async fn apply_all_action(
        &mut self,
        action: HunkAction,
        all_sources: bool,
    ) -> Result<Vec<HunkId>, HunkActionError> {
        // Collect all hunks grouped by file
        let files_with_hunks: Vec<(PathBuf, Vec<Arc<Hunk>>)> = self
            .file_states
            .iter()
            .filter(|(_, state)| !state.hunks.is_empty())
            .map(|(path, state)| (path.clone(), state.hunks.clone()))
            .collect();

        if files_with_hunks.is_empty() {
            return Ok(vec![]);
        }

        self.apply_action_batch(&files_with_hunks, action, all_sources)
            .await
    }

    /// Apply action (accept/reject) to all hunks for a specific turn.
    /// Uses batched processing to avoid stale hunk IDs during recomputation.
    pub(super) async fn apply_turn_action(
        &mut self,
        prompt_index: usize,
        action: HunkAction,
    ) -> Result<Vec<HunkId>, HunkActionError> {
        // Collect all hunks for this turn, grouped by file
        let mut files_with_hunks: std::collections::HashMap<PathBuf, Vec<Arc<Hunk>>> =
            std::collections::HashMap::new();

        for (path, state) in &self.file_states {
            let turn_hunks: Vec<Arc<Hunk>> = state
                .hunks
                .iter()
                .filter(|h| h.source.prompt_index() == Some(prompt_index))
                .cloned()
                .collect();

            if !turn_hunks.is_empty() {
                files_with_hunks.insert(path.clone(), turn_hunks);
            }
        }

        if files_with_hunks.is_empty() {
            return Ok(vec![]);
        }

        let files_vec: Vec<_> = files_with_hunks.into_iter().collect();
        self.apply_action_batch(&files_vec, action, false).await
    }

    /// Internal batched action processor.
    /// Processes all hunks for each file atomically.
    ///
    /// A file that is refused or fails is left alone and the others go on; what
    /// was left comes back in [`HunkActionError::Refused`] or, when a file
    /// could not be read or written, [`HunkActionError::Failed`].
    async fn apply_action_batch(
        &mut self,
        files_with_hunks: &[(PathBuf, Vec<Arc<Hunk>>)],
        action: HunkAction,
        all_sources: bool,
    ) -> Result<Vec<HunkId>, HunkActionError> {
        let mut affected_hunk_ids = Vec::new();
        let mut undone = Undone::default();

        for (path, hunks) in files_with_hunks {
            let hunks: Vec<Arc<Hunk>> = match action {
                HunkAction::Reject if !all_sources => hunks
                    .iter()
                    .filter(|h| h.source.is_agent_edit())
                    .cloned()
                    .collect(),
                _ => hunks.clone(),
            };
            if hunks.is_empty() {
                continue;
            }

            match action {
                HunkAction::Accept => {
                    self.accept_hunks_batch(path, &hunks).await?;
                }
                HunkAction::Reject => {
                    let unknown = !all_sources
                        && self
                            .file_states
                            .get(path)
                            .is_some_and(|s| s.pre_agent == PreAgent::Unknown);
                    if unknown {
                        undone.unknown_base.push(path.clone());
                        continue;
                    }
                    if let Err(error) = self.reject_hunks_batch(path, &hunks, all_sources).await {
                        undone.add(path, error);
                        continue;
                    }
                }
            }

            let accepted = matches!(action, HunkAction::Accept);
            for hunk in &hunks {
                self.update_session_stats(&hunk.line_info, accepted);
                self.remove_from_turn_index(&hunk.id, &hunk.source);
                affected_hunk_ids.push(hunk.id.clone());
            }
        }

        undone.finish(affected_hunk_ids)
    }

    /// Accept multiple hunks for a file atomically.
    /// Patches baseline incrementally, then moves the remaining hunks once.
    async fn accept_hunks_batch(
        &mut self,
        path: &Path,
        hunks: &[Arc<Hunk>],
    ) -> Result<(), HunkActionError> {
        if hunks.is_empty() {
            return Ok(());
        }

        {
            let Some(state) = self.file_states.get_mut(path) else {
                return Ok(());
            };

            // Special case: file creation (no baseline)
            if matches!(state.baseline, FileContentState::Missing) {
                // Accepting all hunks for a new file just sets baseline = current
                state.baseline = state.current_content.clone();
                state.baseline_accepted = true;
                let hunk_ids: Vec<HunkId> = hunks.iter().map(|h| h.id.clone()).collect();
                state.hunks.retain(|h| !hunk_ids.contains(&h.id));

                // Send events
                for hunk in hunks {
                    self.send_event(HunkEvent::HunkRemoved {
                        path: path.to_path_buf(),
                        hunk_id: hunk.id.clone(),
                        reason: HunkRemovalReason::Accepted,
                    });
                }
                self.send_event(HunkEvent::BaselineUpdated {
                    path: path.to_path_buf(),
                });

                return Ok(());
            }

            // Patch baseline for each hunk (process end-to-start to avoid shifts)
            let mut sorted_hunks = hunks.to_vec();
            sorted_hunks.sort_by_key(|h| std::cmp::Reverse(h.line_info.old_start));
            for hunk in &sorted_hunks {
                if let FileContentState::Full(baseline) = &state.baseline {
                    let patched = patch_lines(
                        baseline,
                        hunk.line_info.old_start,
                        hunk.line_info.old_count,
                        &hunk.new_text,
                    );
                    state.baseline = FileContentState::Full(patched);
                }
            }
            state.baseline_accepted = true;

            // Remove all accepted hunks
            let hunk_ids: Vec<HunkId> = hunks.iter().map(|h| h.id.clone()).collect();
            state.hunks.retain(|h| !hunk_ids.contains(&h.id));
        }

        // Send events
        for hunk in hunks {
            self.send_event(HunkEvent::HunkRemoved {
                path: path.to_path_buf(),
                hunk_id: hunk.id.clone(),
                reason: HunkRemovalReason::Accepted,
            });
        }
        self.send_event(HunkEvent::BaselineUpdated {
            path: path.to_path_buf(),
        });

        self.shift_remaining(path, hunks, true);

        Ok(())
    }

    /// Reject hunks of one file: undo exactly their lines in the bytes on disk.
    ///
    /// Writes nothing, and returns [`HunkActionError::Refused`], when the user
    /// edited inside a hunk or the file on disk no longer holds the hunks where
    /// they were: the user decides, through a forced reject.
    async fn reject_hunks_batch(
        &mut self,
        path: &Path,
        hunks: &[Arc<Hunk>],
        all_sources: bool,
    ) -> Result<(), HunkActionError> {
        if hunks.is_empty() {
            return Ok(());
        }
        let Some(state) = self.file_states.get(path) else {
            return Ok(());
        };
        if matches!(state.baseline, FileContentState::Missing)
            && state.pre_agent == PreAgent::Unknown
            && hunks.iter().any(|h| h.source.is_agent_edit())
        {
            return Err(HunkActionError::Refused {
                conflicts: vec![],
                unknown_base: vec![path.to_path_buf()],
                affected: vec![],
            });
        }

        let disk = read_disk(path).await?;
        // The tracker may have missed a save: record it as the user's edit first,
        // so the hunks index exactly what is on disk.
        self.resync_from_disk(path).await;
        // The agent's changes were already undone by hand. No hunks on a file
        // that differs from its base means "cannot tell", not "undone".
        if hunks.iter().all(|h| h.source.is_agent_edit())
            && self.file_states.get(path).is_some_and(|s| {
                (!s.hunks.is_empty() || s.current_content == s.baseline)
                    && !s.hunks.iter().any(|h| h.source.is_agent_edit())
            })
        {
            return Ok(());
        }
        let planned = self
            .file_states
            .get(path)
            .and_then(|state| plan_reject(state, hunks, disk.as_deref()));
        let (hunks, new) = planned.map_or((vec![], None), |(h, new)| (h, Some(new)));

        let written = match &new {
            Some(new) => {
                // A reject of all sources that lands on the base leaves nothing of the user's in the file; a save
                // the tracker missed stays in it, and stays theirs.
                let approved = all_sources
                    && self.file_states.get(path).is_some_and(|s| {
                        let new = new.clone();
                        s.baseline == new.map_or(FileContentState::Missing, FileContentState::Full)
                    });
                self.checked_write(path, disk.clone(), new.clone(), approved)
                    .await?
            }
            None => false,
        };
        let Some(new) = new.filter(|_| written) else {
            return Err(self.refuse_conflict(path).await?);
        };

        let Some(state) = self.file_states.get_mut(path) else {
            return Ok(());
        };
        state.current_content = new.map_or(FileContentState::Missing, FileContentState::Full);
        let hunk_ids: Vec<HunkId> = hunks.iter().map(|h| h.id.clone()).collect();
        state.hunks.retain(|h| !hunk_ids.contains(&h.id));

        for hunk in &hunks {
            self.send_event(HunkEvent::HunkRemoved {
                path: path.to_path_buf(),
                hunk_id: hunk.id.clone(),
                reason: HunkRemovalReason::Rejected,
            });
        }

        self.shift_remaining(path, &hunks, false);
        self.drop_base_if_done(path).await;

        Ok(())
    }

    /// Re-sync the tracker to the file on disk, as the user's edit.
    async fn resync_from_disk(&mut self, path: &Path) {
        let on_disk = read_file_bounded(path).await;
        if let Some(state) = self.file_states.get(path)
            && state.current_content != on_disk
        {
            let source = if state.is_agent_file {
                HunkSource::ExternalEditOnAgentFile
            } else {
                HunkSource::External
            };
            self.recompute_hunks(path, Some(on_disk), source).await;
        }
    }

    /// Once no agent hunk is left and nothing was accepted, the file's base
    /// goes back to git HEAD, so the user's own edits show again; the next
    /// agent write records a new base. A file git does not have keeps its base:
    /// against HEAD the user's whole file would be a "created" hunk, and a
    /// reject of that deletes it.
    async fn drop_base_if_done(&mut self, path: &Path) {
        let done = self.file_states.get(path).is_some_and(|s| {
            s.pre_agent == PreAgent::Known
                && !s.baseline_accepted
                && !s.hunks.iter().any(|h| h.source.is_agent_edit())
        });
        if !done {
            return;
        }
        let head = self.read_baseline(path).await;
        let Some(state) = self.file_states.get_mut(path) else {
            return;
        };
        if head == FileContentState::Missing && state.baseline != head {
            return;
        }
        state.baseline = head;
        state.pre_agent = PreAgent::Unset;
        let current = state.current_content.clone();
        self.clear_hunks(path);
        self.recompute_hunks(path, Some(current), HunkSource::ExternalEditOnAgentFile)
            .await;
    }

    /// Build the refusal for a file a reject did not write, after re-syncing
    /// the tracker to what is on disk (a save it may have missed), so the hunk
    /// the user edited shows as touched from now on.
    async fn refuse_conflict(&mut self, path: &Path) -> Result<HunkActionError, HunkActionError> {
        self.resync_from_disk(path).await;
        // A forced reject needs the content from before the agent: without it, asking cannot help.
        if self
            .file_states
            .get(path)
            .is_some_and(|s| s.pre_agent != PreAgent::Known)
        {
            return Ok(HunkActionError::Refused {
                conflicts: vec![],
                unknown_base: vec![path.to_path_buf()],
                affected: vec![],
            });
        }
        let disk = read_disk(path).await?;
        Ok(HunkActionError::Refused {
            conflicts: vec![RejectConflict {
                path: path.to_path_buf(),
                hash: content_hash(disk.as_deref()),
            }],
            unknown_base: vec![],
            affected: vec![],
        })
    }

    /// Reject anyway: put back each approved file's content from before the
    /// agent's first edit (with every accept since), whole.
    ///
    /// A file is written only if its bytes still hash to the approved hash,
    /// the hash the user was shown. A mismatch is a conflict again, with the
    /// new hash. An empty list writes nothing.
    pub(super) async fn force_reject(
        &mut self,
        approved: Vec<RejectConflict>,
    ) -> Result<Vec<HunkId>, HunkActionError> {
        let mut affected = Vec::new();
        let mut undone = Undone::default();
        for approval in approved {
            let path = approval.path.clone();
            match self.force_reject_file(approval).await {
                Ok(hunks) => affected.extend(hunks),
                Err(error) => undone.add(&path, error),
            }
        }
        undone.finish(affected)
    }

    async fn force_reject_file(
        &mut self,
        approval: RejectConflict,
    ) -> Result<Vec<HunkId>, HunkActionError> {
        let RejectConflict { path, hash } = approval;
        // Nothing of the agent's is left here (a repeated answer): say so, never a silent
        // success, and never a conflict, which would only be asked again.
        let state = self.file_states.get(&path);
        if !state.is_some_and(|s| s.hunks.iter().any(|h| h.source.is_agent_edit())) {
            // "None left" is only known when the tracker still compares text: hunks are listed, or the
            // file is back at its base. A file that is no longer text may still hold the agent's lines.
            let known =
                state.is_none_or(|s| !s.hunks.is_empty() || s.current_content == s.baseline);
            let reason = if known {
                format!(
                    "Nothing was rejected: no agent change is left in {}",
                    path.display()
                )
            } else {
                format!(
                    "Nothing was rejected: {} is no longer text Fuigo can compare",
                    path.display()
                )
            };
            return Err(HunkActionError::Failed {
                failures: vec![(path, reason)],
                conflicts: vec![],
                unknown_base: vec![],
                affected: vec![],
            });
        }
        let new = match state {
            Some(state) => match (&state.pre_agent, &state.baseline) {
                (PreAgent::Known, FileContentState::Full(text)) => Some(Some(text.clone())),
                (PreAgent::Known, FileContentState::Missing) => Some(None),
                _ => None,
            },
            None => None,
        };
        let Some(new) = new else {
            return Err(HunkActionError::Refused {
                conflicts: vec![],
                unknown_base: vec![path],
                affected: vec![],
            });
        };
        let disk = read_disk(&path).await?;
        let written = content_hash(disk.as_deref()) == hash
            && self.checked_write(&path, disk, new, true).await?;
        if !written {
            let hash = content_hash(read_disk(&path).await?.as_deref());
            return Err(HunkActionError::Refused {
                conflicts: vec![RejectConflict { path, hash }],
                unknown_base: vec![],
                affected: vec![],
            });
        }

        let mut affected = Vec::new();
        let Some(state) = self.file_states.get_mut(&path) else {
            return Ok(affected);
        };
        state.current_content = state.baseline.clone();
        state.baseline_accepted = false;
        let hunks = std::mem::take(&mut state.hunks);
        for hunk in hunks {
            self.update_session_stats(&hunk.line_info, false);
            self.remove_from_turn_index(&hunk.id, &hunk.source);
            self.send_event(HunkEvent::HunkRemoved {
                path: path.clone(),
                hunk_id: hunk.id.clone(),
                reason: HunkRemovalReason::Rejected,
            });
            affected.push(hunk.id.clone());
        }
        self.drop_base_if_done(&path).await;
        Ok(affected)
    }

    /// Hand `new` (`None` deletes) to the session's writer, which places it only
    /// while the file still holds `expected`. False = it does not.
    async fn checked_write(
        &self,
        path: &Path,
        expected: Option<Vec<u8>>,
        new: Option<String>,
        approved: bool,
    ) -> Result<bool, HunkActionError> {
        let deletes = new.is_none();
        let written = match &self.reject_writer {
            Some(writer) => {
                writer
                    .write(RejectWrite {
                        path: path.to_path_buf(),
                        expected,
                        new,
                        approved,
                    })
                    .await
            }
            None => Err(std::io::Error::other(
                "this session cannot change files for a reject",
            )),
        };
        written.map_err(|source| {
            let path = path.to_path_buf();
            if deletes {
                HunkActionError::DeleteError { path, source }
            } else {
                HunkActionError::WriteError { path, source }
            }
        })
    }
}

/// The hunks as they are in `state` now, and the file's content after undoing
/// exactly them (no content: delete the file). `None` when that could also undo
/// a user's edit, or when the file on disk is not what the hunks index.
fn plan_reject(
    state: &FileHunkState,
    hunks: &[Arc<Hunk>],
    disk: Option<&[u8]>,
) -> Option<(Vec<Arc<Hunk>>, Option<String>)> {
    let mut hunks: Vec<Arc<Hunk>> = hunks
        .iter()
        // A hunk that grew or changed since it was asked for keeps its id.
        .map(|wanted| {
            let same = |h: &&Arc<Hunk>| h.id == wanted.id && hunks_match_content(h, wanted);
            state.hunks.iter().find(same).cloned()
        })
        .collect::<Option<_>>()?;
    if hunks.iter().any(|h| h.user_touched)
        || disk != state.current_content.as_str().map(str::as_bytes)
    {
        return None;
    }
    let new = match (&state.baseline, &state.current_content) {
        // The file was deleted: restore it.
        (FileContentState::Full(baseline), FileContentState::Missing) => Some(baseline.clone()),
        // The file was created: delete it.
        (FileContentState::Missing, FileContentState::Full(_)) => None,
        (FileContentState::Full(_), FileContentState::Full(current)) => {
            Some(undo_hunks(current, &mut hunks)?)
        }
        _ => return None,
    };
    Some((hunks, new))
}

/// Undo `hunks` in `current`. `None` when a hunk's lines are not there.
fn undo_hunks(current: &str, hunks: &mut [Arc<Hunk>]) -> Option<String> {
    let lines = split_lines(current);
    // End to start, so earlier hunks' line numbers stay valid.
    hunks.sort_by_key(|h| std::cmp::Reverse(h.line_info.new_start));
    let mut text = current.to_string();
    for hunk in hunks {
        let info = &hunk.line_info;
        let start = info.new_start.saturating_sub(1);
        let here = lines.get(start..start.saturating_add(info.new_count))?;
        if here.concat() != hunk.new_text {
            return None;
        }
        text = patch_lines(
            &text,
            info.new_start,
            info.new_count,
            hunk.old_text.as_deref().unwrap_or(""),
        );
    }
    Some(text)
}

/// The file's bytes, without following a link (`None` when absent).
async fn read_disk(path: &Path) -> Result<Option<Vec<u8>>, HunkActionError> {
    match tokio::fs::symlink_metadata(path).await {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(HunkActionError::ReadError {
            path: path.to_path_buf(),
            source,
        }),
        Ok(meta) if meta.file_type().is_symlink() => Err(HunkActionError::WriteError {
            path: path.to_path_buf(),
            source: std::io::Error::other("the path is a symbolic link; not changed"),
        }),
        // Reading a pipe would block.
        Ok(meta) if !meta.is_file() => Err(HunkActionError::ReadError {
            path: path.to_path_buf(),
            source: std::io::Error::other("not a regular file"),
        }),
        Ok(_) => {
            tokio::fs::read(path)
                .await
                .map(Some)
                .map_err(|source| HunkActionError::ReadError {
                    path: path.to_path_buf(),
                    source,
                })
        }
    }
}
