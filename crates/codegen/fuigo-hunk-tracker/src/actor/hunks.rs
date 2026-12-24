//! Hunk recomputation and diff event emission for the HunkTrackerActor.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::diff::{
    compute_hunks, find_matching_old_hunk, hunk_moved, hunks_match_content, hunks_overlap,
    split_lines,
};
use crate::events::{HunkEvent, HunkRemovalReason};
use crate::types::{Hunk, HunkId, HunkSource};

use super::HunkTrackerActor;
use super::file_utils::missing_content;
use super::state::FileContentState;

/// A diff of text this long (the larger side, in bytes) runs off the actor's thread: it
/// can take seconds. Up to 100 KB the worst case measured is 26 ms, so that stays inline.
const INLINE_DIFF_LIMIT: usize = 100 * 1024;

impl HunkTrackerActor {
    /// Recompute hunks for a file and emit events.
    /// Also updates the turn_index for O(1) prompt_index lookup.
    ///
    /// **Invariant:** `source` must reflect a single edit origin per call.
    /// The actor processes commands sequentially (one at a time via
    /// `cmd_rx.recv()`), so agent writes (`RecordAgentWrite`) and external
    /// edits (`HandleFileChange`) never share the same invocation. All
    /// `HunkContentChanged` events emitted from one call therefore share
    /// the same `trigger_source`, which is correct.
    ///
    /// Takes `Option<FileContentState>` to preserve explicit Binary/TooLarge states
    /// through recomputation.
    pub(super) async fn recompute_hunks(
        &mut self,
        path: &Path,
        new_current: Option<FileContentState>,
        source: HunkSource,
    ) {
        let Some(state) = self.file_states.get_mut(path) else {
            return;
        };

        let old_hunks = std::mem::take(&mut state.hunks);

        // No labels to carry over: the content was not text, or it differs from
        // the base and has no hunks (the diff timed out).
        let labels_gone = match (&state.baseline, &state.current_content) {
            (FileContentState::Full(base), FileContentState::Full(current)) => {
                old_hunks.is_empty() && base != current
            }
            (_, FileContentState::Full(_) | FileContentState::Missing) => false,
            _ => true,
        };

        // Update current_content with the new state (preserves Binary/TooLarge)
        state.current_content = new_current.unwrap_or_else(missing_content);

        // Compute new hunks from baseline vs current
        // Only diff Full vs Full states; clear hunks for non-diffable states
        let mut new_hunks = match (&state.baseline, &state.current_content) {
            // Both Full - normal diff
            (FileContentState::Full(baseline), FileContentState::Full(current)) => {
                if baseline.len().max(current.len()) > INLINE_DIFF_LIMIT {
                    // Awaited here, so the actor still takes one message at a time. A failed task
                    // gives no hunks, as a diff that timed out does.
                    let (baseline, current, path) =
                        (baseline.clone(), current.clone(), path.to_path_buf());
                    tokio::task::spawn_blocking(move || {
                        compute_hunks(&path, &baseline, &current, source)
                    })
                    .await
                    .unwrap_or_default()
                } else {
                    compute_hunks(path, baseline, current, source)
                }
            }
            // Baseline Full, current deleted - whole file deleted
            (FileContentState::Full(baseline), FileContentState::Missing) => {
                if baseline.is_empty() {
                    vec![]
                } else {
                    vec![Hunk::file_deleted(
                        path.to_path_buf(),
                        baseline.clone(),
                        source,
                    )]
                }
            }
            // Baseline Full, current TooLarge/Binary/LfsPointer - can't diff, clear hunks
            (FileContentState::Full(_), FileContentState::TooLarge { .. })
            | (FileContentState::Full(_), FileContentState::Binary { .. })
            | (FileContentState::Full(_), FileContentState::LfsPointer { .. }) => {
                vec![]
            }
            // No baseline (Missing), current Full - whole file added
            (FileContentState::Missing, FileContentState::Full(current)) => {
                if current.is_empty() {
                    vec![]
                } else {
                    vec![Hunk::file_created(
                        path.to_path_buf(),
                        current.clone(),
                        source,
                    )]
                }
            }
            // Baseline TooLarge/Binary/LfsPointer, current Full - can't diff baseline, clear hunks
            (FileContentState::TooLarge { .. }, FileContentState::Full(_))
            | (FileContentState::Binary { .. }, FileContentState::Full(_))
            | (FileContentState::LfsPointer { .. }, FileContentState::Full(_)) => {
                vec![]
            }
            // All other combinations - no hunks (both non-Full, or both Missing, etc.)
            _ => vec![],
        };

        // Preserve hunk IDs and sources from matching old hunks
        // Track claimed old hunk IDs to prevent duplicates when one old hunk splits into multiple
        let mut claimed_old_ids: HashSet<HunkId> = HashSet::new();

        // A hunk with the same content at the same base line is the same hunk.
        // Settle these first, so an identical edit elsewhere cannot take their label.
        let mut settled = vec![false; new_hunks.len()];
        for (new_hunk, settled) in new_hunks.iter_mut().zip(&mut settled) {
            if let Some(same) = old_hunks.iter().find(|o| {
                hunks_match_content(o, new_hunk)
                    && o.line_info.old_start == new_hunk.line_info.old_start
            }) {
                claimed_old_ids.insert(same.id.clone());
                new_hunk.id = same.id.clone();
                new_hunk.source = same.source;
                new_hunk.user_touched = same.user_touched;
                *settled = true;
            }
        }

        // Every other new hunk holds this edit, or lines of an old hunk that did
        // not carry over. If one of those was the other party's (or touched), no
        // diff can say which of these hunks its lines are in now: a reject of any
        // of them asks. Labels are also gone after a state that has no hunks.
        let lost: Vec<_> = old_hunks
            .iter()
            .filter(|o| !claimed_old_ids.contains(&o.id))
            .collect();
        let lost_other = lost
            .iter()
            .find(|o| o.user_touched || o.source.is_agent_edit() != source.is_agent_edit())
            .copied();
        let asks = lost_other.is_some() || labels_gone;

        // A line the user moved is two of their hunks: one adds it, one removes
        // it. When the agent's write changes the first, the second may now show
        // what the agent removed. The last line may have no line ending.
        let moved: HashSet<&str> = lost
            .iter()
            .filter(|o| source.is_agent_edit() && !o.source.is_agent_edit())
            .flat_map(|o| split_lines(&o.new_text))
            .map(str::trim_end)
            .collect();

        for (new_hunk, settled) in new_hunks.iter_mut().zip(settled) {
            if settled {
                let mut old = split_lines(new_hunk.old_text.as_deref().unwrap_or("")).into_iter();
                if !new_hunk.source.is_agent_edit() && old.any(|l| moved.contains(l.trim_end())) {
                    new_hunk.source = source;
                    new_hunk.user_touched = true;
                }
                continue;
            }
            let best_match = find_matching_old_hunk(new_hunk, &old_hunks);

            // Preserve the hunk ID for continuity. When one old hunk splits, only
            // the first part keeps its ID.
            if let Some(best) = best_match
                && claimed_old_ids.insert(best.id.clone())
            {
                new_hunk.id = best.id.clone();
                // Same party, only moved: it keeps its turn.
                if !asks && hunks_match_content(best, new_hunk) {
                    new_hunk.source = best.source;
                }
            }

            if let Some(other) = lost_other
                && !source.is_agent_edit()
            {
                // The agent's turn: that of the hunk it came from, if known.
                new_hunk.source = best_match
                    .filter(|b| b.source.is_agent_edit() && lost.iter().any(|o| o.id == b.id))
                    .unwrap_or(other)
                    .source;
            }
            new_hunk.user_touched = asks && new_hunk.source.is_agent_edit();
        }

        // Wrap hunks in Arc for cheap cloning
        let arc_hunks: Vec<Arc<Hunk>> = new_hunks.iter().cloned().map(Arc::new).collect();
        state.hunks = arc_hunks.clone();

        // Update turn_index: remove old hunk IDs, add new ones
        for old_hunk in &old_hunks {
            if let Some(prompt_index) = old_hunk.source.prompt_index()
                && let Some(set) = self.turn_index.get_mut(&prompt_index)
            {
                set.remove(&old_hunk.id);
            }
        }
        for new_hunk in &arc_hunks {
            if let Some(prompt_index) = new_hunk.source.prompt_index() {
                self.turn_index
                    .entry(prompt_index)
                    .or_default()
                    .insert(new_hunk.id.clone());
            }
        }

        // Diff old hunks vs new hunks → emit Added/Removed/Moved/ContentChanged events
        self.emit_hunk_diff_events(path, &old_hunks, &arc_hunks, source);
    }

    /// Move a file's remaining hunks after `done` went into the base (accept)
    /// or out of the file (reject). They are still a valid diff, so only their
    /// line numbers change: no new diff, and every label stays.
    pub(super) fn shift_remaining(&mut self, path: &Path, done: &[Arc<Hunk>], accepted: bool) {
        let Some(state) = self.file_states.get_mut(path) else {
            return;
        };
        // Its hunks index the lines from before this action.
        state.before_external = None;
        let mut moved = Vec::new();
        for hunk in &mut state.hunks {
            let above = done
                .iter()
                .filter(|d| d.line_info.old_start < hunk.line_info.old_start);
            let (old, new) = above.fold((0, 0), |(old, new), d| {
                (old + d.line_info.old_count, new + d.line_info.new_count)
            });
            if old == new {
                continue;
            }
            let info = &mut Arc::make_mut(hunk).line_info;
            if accepted {
                info.old_start = (info.old_start + new).saturating_sub(old);
            } else {
                info.new_start = (info.new_start + old).saturating_sub(new);
            }
            moved.push(HunkEvent::HunkMoved {
                path: path.to_path_buf(),
                hunk_id: hunk.id.clone(),
                new_line_info: hunk.line_info.clone(),
            });
        }
        for event in moved {
            self.send_event(event);
        }
    }

    /// Emit events for the difference between old and new hunks.
    ///
    /// `trigger_source` is the source of the edit that triggered this recomputation
    /// (before any source-preservation logic). It is forwarded to `HunkContentChanged`
    /// so that LOC tracking can attribute in-place changes to the correct author.
    fn emit_hunk_diff_events(
        &self,
        path: &Path,
        old_hunks: &[Arc<Hunk>],
        new_hunks: &[Arc<Hunk>],
        trigger_source: HunkSource,
    ) {
        // Find removed hunks (in old but no overlap with any new hunk)
        // A hunk is removed only if it doesn't overlap with any new hunk
        for old_hunk in old_hunks {
            let has_overlap = new_hunks
                .iter()
                .any(|n| hunks_overlap(old_hunk, n) || hunks_match_content(old_hunk, n));
            if !has_overlap {
                self.send_event(HunkEvent::HunkRemoved {
                    path: path.to_path_buf(),
                    hunk_id: old_hunk.id.clone(),
                    reason: HunkRemovalReason::Superseded,
                });
            }
        }

        // Find added and moved hunks
        for new_hunk in new_hunks {
            // Check for exact content match first
            let exact_match = old_hunks.iter().find(|o| hunks_match_content(o, new_hunk));

            match exact_match {
                Some(old_hunk) if hunk_moved(old_hunk, new_hunk) => {
                    self.send_event(HunkEvent::HunkMoved {
                        path: path.to_path_buf(),
                        hunk_id: old_hunk.id.clone(),
                        new_line_info: new_hunk.line_info.clone(),
                    });
                }
                Some(_) => {
                    // Same content, same position - no event needed
                }
                None => {
                    // No exact match - check if there's any overlap
                    let has_overlap = old_hunks.iter().any(|o| hunks_overlap(o, new_hunk));
                    if !has_overlap {
                        // Truly new hunk with no relation to old hunks
                        self.send_event(HunkEvent::HunkAdded {
                            path: path.to_path_buf(),
                            hunk: new_hunk.clone(),
                        });
                    } else {
                        // Hunk grew/merged/changed in place — ID was already
                        // preserved in recompute_hunks. Find the matching old
                        // hunk by ID to get previous line counts for delta
                        // computation. Fall back to the overlapping hunk if
                        // no ID match (e.g., hunk split/merge scenarios).
                        let prev = old_hunks
                            .iter()
                            .find(|o| o.id == new_hunk.id)
                            .or_else(|| old_hunks.iter().find(|o| hunks_overlap(o, new_hunk)));
                        let (prev_lines_added, prev_lines_removed) = prev
                            .map(|h| (h.line_info.new_count, h.line_info.old_count))
                            .unwrap_or((0, 0));

                        self.send_event(HunkEvent::HunkContentChanged {
                            path: path.to_path_buf(),
                            hunk: new_hunk.clone(),
                            trigger_source,
                            prev_lines_added,
                            prev_lines_removed,
                        });
                    }
                }
            }
        }
    }
}
