use std::path::{Component, Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::types::resources::{Cwd, GitignoreFilter, Resources};

use super::types::SchedulerGitIgnored;

pub(super) fn trusted(resources: &Resources) -> bool {
    resources
        .get::<Cwd>()
        .zip(resources.get::<super::types::SchedulerFolderTrust>())
        .is_some_and(|(cwd, trust)| (trust.0)(&cwd.0))
}

/// The session's trust lookup says no. Timed runs are skipped then; a scheduler the session gave no lookup is not gated.
pub(super) fn untrusted_for_timers(resources: &Resources) -> bool {
    resources
        .get::<super::types::SchedulerFolderTrust>()
        .is_some()
        && !trusted(resources)
}

pub(super) const TIMED_UNTRUSTED: &str = "Timed runs are skipped until this folder is trusted.";

fn relative(path: &Path) -> bool {
    path.components().next().is_some()
        && path.components().all(|c| matches!(c, Component::Normal(_)))
}

pub(super) fn patterns(globs: &[String]) -> Option<GlobSet> {
    let mut set = GlobSetBuilder::new();
    for glob in globs {
        if !relative(Path::new(glob)) || glob.chars().any(char::is_control) {
            return None;
        }
        set.add(
            GlobBuilder::new(glob)
                .literal_separator(true)
                .build()
                .ok()?,
        );
    }
    set.build().ok()
}

pub(super) fn changed_paths(globs: &[String], paths: &[std::path::PathBuf]) -> Vec<String> {
    let Some(set) = patterns(globs) else {
        return Vec::new();
    };
    let mut matched = std::collections::BTreeSet::new();
    for path in paths {
        if let Some(text) = path.to_str()
            && text.len() <= 256
            && !text.chars().any(char::is_control)
            && relative(path)
            && set.is_match(path)
        {
            matched.insert(text);
        }
    }
    let more = matched.len().saturating_sub(50);
    let mut paths: Vec<_> = matched.into_iter().take(50).map(str::to_owned).collect();
    if more > 0 {
        paths.push(format!("and {more} more"));
    }
    paths
}

/// Joins the changes that arrived inside one minute: the paths sorted, at most 50, then one "and N more" line.
pub(super) fn merge_changed(earlier: Vec<String>, later: Vec<String>) -> Vec<String> {
    let mut more = 0usize;
    let mut merged = std::collections::BTreeSet::new();
    for path in earlier.into_iter().chain(later) {
        match path
            .strip_prefix("and ")
            .and_then(|rest| rest.strip_suffix(" more"))
            .and_then(|count| count.parse::<usize>().ok())
        {
            Some(count) => more = more.saturating_add(count),
            None => {
                merged.insert(path);
            }
        }
    }
    more = more.saturating_add(merged.len().saturating_sub(50));
    let mut paths: Vec<_> = merged.into_iter().take(50).collect();
    if more > 0 {
        paths.push(format!("and {more} more"));
    }
    paths
}

pub(super) fn warnings(resources: &Resources, globs: &[String]) -> Vec<String> {
    if globs.is_empty() {
        return untrusted_for_timers(resources)
            .then(|| TIMED_UNTRUSTED.to_owned())
            .into_iter()
            .collect();
    }
    let mut warnings = Vec::new();
    if !trusted(resources) {
        warnings.push("File triggers are inactive until this folder is trusted.".into());
    }
    if let Some(cwd) = resources.get::<Cwd>()
        && (globs
            .iter()
            .any(|glob| under_ignored_folder(&cwd.0, resources.get::<GitignoreFilter>(), glob))
            || resources
                .get::<SchedulerGitIgnored>()
                .is_some_and(|ignore| {
                    let folders: Vec<_> = globs
                        .iter()
                        .flat_map(|glob| literal_folders(glob))
                        .collect();
                    !folders.is_empty() && (ignore.0)(&cwd.0, &folders)
                }))
    {
        warnings.push(
            "A file trigger pattern lies under a Git-ignored folder. Changes there do not trigger this schedule.".into(),
        );
    }
    warnings
}

fn literal_folders(glob: &str) -> impl Iterator<Item = PathBuf> + '_ {
    glob.rsplit_once('/')
        .map_or("", |(parent, _)| parent)
        .split('/')
        .take_while(|part| !part.is_empty() && !part.contains(['*', '?', '[', '{', '\\']))
        .scan(PathBuf::new(), |prefix, part| {
            prefix.push(part);
            Some(prefix.clone())
        })
}

fn under_ignored_folder(cwd: &Path, ignore: Option<&GitignoreFilter>, glob: &str) -> bool {
    let mut scoped_rules = Vec::new();
    for folder in literal_folders(glob) {
        let dir = cwd.join(folder);
        let Some(parent) = dir.parent() else { continue };
        let rules_path = parent.join(".gitignore");
        if rules_path.is_file() {
            let mut builder = ignore::gitignore::GitignoreBuilder::new(parent);
            let _ = builder.add(rules_path);
            if let Ok(rules) = builder.build() {
                scoped_rules.push(rules);
            }
        }
        let scoped = scoped_rules
            .iter()
            .rev()
            .map(|rules| rules.matched_path_or_any_parents(&dir, true))
            .find(|matched| !matched.is_none());
        if scoped.map_or_else(
            || {
                ignore.is_some_and(|ignore| {
                    ignore.is_logical_path_ignored(&dir)
                        || ignore.is_logical_path_ignored(&dir.join("*"))
                })
            },
            |matched| matched.is_ignore(),
        ) {
            return true;
        }
    }
    false
}
