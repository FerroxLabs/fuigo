//! The copies of the repository a run's isolated agents made (F1/G, R-250). They stay on disk, so every way out of a run
//! names them, by their ids in the worktree database: an id is letters, digits, `-`, `_` and `.`, so the command needs no
//! quoting in any shell, and `fuigo worktree rm` checks that the folder is still the one recorded under it.

use fuigo_fast_worktree::{ListFilter, RegistryOpen, WorktreeDb, WorktreeKind};

use super::tracker::WorkflowRunState;

/// A cancelled or interrupted agent may never have returned its path. Creation records the run before the agent starts.
pub(crate) fn find(run_id: &str) -> Option<Vec<(String, String)>> {
    let db = match WorktreeDb::open_read_only(&crate::util::fuigo_home::fuigo_home()) {
        RegistryOpen::Opened { db, .. } => db,
        RegistryOpen::Absent { .. } => return Some(Vec::new()),
        RegistryOpen::Busy { error, .. } | RegistryOpen::Failed { error, .. } => {
            tracing::warn!(%error, "could not read the worktree database for a workflow run");
            return None;
        }
    };
    let mut found = db
        .list(&ListFilter {
            kind: Some(WorktreeKind::Subagent),
            ..Default::default()
        })
        .ok()?;
    found.retain(|record| {
        record
            .metadata
            .as_ref()
            .and_then(|m| m["workflow_run_id"].as_str())
            == Some(run_id)
            && record.path.is_dir()
    });
    found.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    Some(
        found
            .into_iter()
            .map(|r| (r.id, r.path.display().to_string()))
            .collect(),
    )
}

/// What to tell the user about the run's copies; empty when it left none. The commands come last.
pub(crate) fn note(run: &WorkflowRunState) -> String {
    let safe = |id: &&String| {
        !id.starts_with('-')
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    let (best, others): (Vec<_>, Vec<_>) = run
        .copies
        .iter()
        .map(|(id, _)| id)
        .filter(safe)
        .map(String::as_str)
        .partition(|id| run.best_copy.as_deref() == Some(*id));
    let command = |ids: &[&str]| format!("\n\n    fuigo worktree rm --force {}", ids.join(" "));
    let mut note = match (best.is_empty(), others.is_empty()) {
        (true, true) => return String::new(),
        (true, false) if run.best_copy.is_some() => String::new(),
        (true, false) => format!(
            "Remove them when you need nothing from them:{}",
            command(&others)
        ),
        (false, true) => String::new(),
        (false, false) => format!(
            "Remove the others and keep the winner:{}\n\n",
            command(&others)
        ),
    };
    if !best.is_empty() {
        note += &format!(
            "Remove the winner after you have taken its changes:{}",
            command(&best)
        );
    }
    if run.status == super::tracker::WorkflowRunStatus::Interrupted
        || run.agents.iter().any(|agent| agent.state == "running")
    {
        note.clear();
    }
    let mut paths = String::new();
    for (id, path) in &run.copies {
        if !run
            .result_summary
            .as_deref()
            .is_some_and(|summary| summary.contains(path))
        {
            paths += &format!(
                "\n- {} ({})",
                fuigo_tty_utils::untrusted(path),
                fuigo_tty_utils::untrusted(id)
            );
        }
    }
    let keep = if run.status.is_resumable() {
        " If you want to resume the run, keep them."
    } else {
        ""
    };
    format!(
        "The copies of the repository this run made stay on disk, with any work in them and a copy of your uncommitted \
         work.{keep}{paths}\n{note}"
    )
}

pub(crate) fn report(run: &WorkflowRunState) -> Option<String> {
    let note = note(run);
    if note.is_empty() {
        return run.result_summary.clone();
    }
    let summary = run
        .result_summary
        .as_deref()
        .unwrap_or_else(|| run.status.as_str());
    Some(format!(
        "{}\n\n{note}",
        fuigo_tty_utils::scrub_model_text(summary)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::workflow::tracker::WorkflowTracker;

    /// The commands name ids only, the winner has a line of its own, and they come last.
    #[test]
    fn the_note_removes_the_others_first_and_never_the_winner_with_them() {
        let mut tracker = WorkflowTracker::default();
        tracker.start_run(
            "wf".into(),
            "best-of-n".into(),
            "o".into(),
            vec![],
            None,
            None,
        );
        let mut note_of = |copies: &[&str], best: Option<&str>| {
            let copies = copies
                .iter()
                .map(|id| (id.to_string(), format!("/copies/{id}")))
                .collect();
            tracker.set_copies("wf", copies, best);
            note(&tracker.get("wf").unwrap())
        };
        let commands = |note: &str| -> Vec<String> {
            let lines = note.lines().map(str::trim);
            lines
                .filter(|l| l.starts_with("fuigo "))
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(note_of(&[], None), "");
        let picked = note_of(&["a-1", "b-2", "c-3"], Some("/copies/b-2"));
        assert_eq!(
            commands(&picked),
            [
                "fuigo worktree rm --force a-1 c-3",
                "fuigo worktree rm --force b-2"
            ]
        );
        assert!(picked.ends_with("b-2"), "{picked}");
        assert_eq!(
            commands(&note_of(&["a-1"], None)),
            ["fuigo worktree rm --force a-1"]
        );
        let unmatched = note_of(&["a-1"], Some("/copies/b-2"));
        assert!(unmatched.contains("/copies/a-1"));
        assert!(commands(&unmatched).is_empty());
        assert_eq!(note_of(&["$(x)", "--all", "a b"], None), "");
    }
}
