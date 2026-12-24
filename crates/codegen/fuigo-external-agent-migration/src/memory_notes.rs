//! Claude Code's per-project memory notes (`~/.claude/projects/<slug>/memory/*.md`) as importable items.
//!
//! Read-only: this module only reads the source files. The caller previews the notes in the import modal and
//! writes the selected ones into Fuigo's workspace memory through `fuigo-memory`.

use std::path::{Path, PathBuf};

use super::config_values::ImportableItem;
use super::scope::find_project_root;

/// A note larger than this is skipped: it is not a note, and the memory store would refuse it anyway.
const MAX_NOTE_BYTES: u64 = 64 * 1024;
/// Upper bound on notes read for one project.
const MAX_NOTES: usize = 200;

/// Claude Code's directory name for a project path: every character that is not an ASCII letter or digit becomes `-`.
/// shortcut: non-ASCII characters map one-for-one, Claude Code maps per UTF-16 unit; revisit if a non-BMP path is reported.
#[must_use]
pub fn claude_project_slug(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The memory notes Claude Code kept for `cwd` (or its project root), as `MemoryNote` items sorted by file name.
///
/// Skips the `MEMORY.md` index, non-`.md` files, symlinks, files over 64 KiB, non-UTF-8 and blank files.
#[must_use]
pub fn scan_memory_notes(home: &Path, cwd: &Path) -> Vec<ImportableItem> {
    // Claude Code's config directory moves with `CLAUDE_CONFIG_DIR`; foreign-session discovery honours it too.
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".claude"));
    scan_memory_notes_in(&config_dir, cwd)
}

/// [`scan_memory_notes`] for an explicit Claude Code config directory.
#[must_use]
pub fn scan_memory_notes_in(config_dir: &Path, cwd: &Path) -> Vec<ImportableItem> {
    let mut candidates = vec![cwd.to_path_buf()];
    let root = find_project_root(cwd);
    if root != cwd {
        candidates.push(root);
    }
    let mut seen = std::collections::HashSet::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for dir in candidates {
        let memory_dir = config_dir
            .join("projects")
            .join(claude_project_slug(&dir))
            .join("memory");
        if !seen.insert(memory_dir.clone()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&memory_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_note = name.ends_with(".md") && name != "MEMORY.md";
            let regular = entry
                .metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= MAX_NOTE_BYTES)
                && entry.file_type().is_ok_and(|t| t.is_file());
            if is_note && regular {
                files.push((name, entry.path()));
            }
        }
    }
    files.sort();
    files.dedup_by(|a, b| a.0 == b.0);
    files
        .into_iter()
        .filter_map(|(name, path)| {
            let body = std::fs::read_to_string(path).ok()?;
            (!body.trim().is_empty()).then_some(ImportableItem::MemoryNote { name, body })
        })
        .take(MAX_NOTES)
        .collect()
}

#[cfg(test)]
#[path = "memory_notes_tests.rs"]
mod tests;
