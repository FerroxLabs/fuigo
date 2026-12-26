//! Git status helpers (compute dirty paths).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use dashmap::DashSet;
use gix::bstr::BString;
use gix::status::index_worktree::Item;
use gix_status::index_as_worktree::{Change, EntryStatus};

use crate::copy::DirtyFilesReport;

/// Result of scanning for modified files, including both paths and counts by category.
pub(crate) struct ModifiedFilesResult {
    /// Set of all relative paths that are modified/untracked/deleted.
    pub paths: DashSet<PathBuf>,
    /// Categorized counts of dirty files.
    pub report: DirtyFilesReport,
}

/// The error for an index in `git_dir` too short to be one (non-empty, under the 12-byte header plus the trailing
/// hash). gix-index slices that hash off without a length check, so opening such a file panics, which is an abort in
/// release builds; every gix open of an index that may be damaged checks here first. An empty or missing index is not
/// damaged: callers keep treating it as empty.
pub(crate) fn damaged_index(git_dir: &Path, hash: gix::hash::Kind) -> Option<anyhow::Error> {
    let path = git_dir.join("index");
    let len = path.metadata().ok()?.len();
    (len > 0 && len < 12 + hash.len_in_bytes() as u64).then(|| {
        anyhow::anyhow!(
            "the git index {} is damaged ({len} bytes, too short to be an index); delete it and run `git reset` to \
             rebuild it from HEAD",
            path.display()
        )
    })
}

/// Get modified files from the source repository.
///
/// This uses `gix`'s `index_worktree_iter` which compares the **index** to the
/// **worktree**. It reports which files have been modified/added/deleted relative
/// to what's staged, but does **not** expose the two-column staged-vs-worktree
/// status (`XY` in porcelain output). For full `XY` semantics (needed by
/// `sync::WorktreeSync`), see the CLI-based parser in `sync.rs`.
///
/// It starts the content filters the repository names, so it has the sandbox's file limits of a command.
///
/// This is a blocking operation.
pub(crate) fn get_modified_files(source: &Path) -> Result<ModifiedFilesResult> {
    fuigo_sandbox::with_command_limits(|| scan_modified_files(source))?
}

fn scan_modified_files(source: &Path) -> Result<ModifiedFilesResult> {
    let repo = gix::discover(source).context("failed to discover git repository")?;
    let modified: DashSet<PathBuf> = DashSet::new();

    if let Some(damaged) = damaged_index(repo.git_dir(), repo.object_hash()) {
        return Err(damaged);
    }
    // Guard against empty index files — gix-index panics when the file
    // is 0 bytes because it tries to slice the trailing hash from an
    // empty mmap (integer underflow in the slice range).
    let index_path = repo.git_dir().join("index");
    if index_path.metadata().map_or(true, |m| m.len() == 0) {
        tracing::debug!(
            path = %source.display(),
            "index file is empty or missing, returning empty modified set"
        );
        return Ok(ModifiedFilesResult {
            paths: modified,
            report: DirtyFilesReport {
                modified_files: 0,
                untracked_files: 0,
                deleted_files: 0,
            },
        });
    }

    let mut modified_count = 0u64;
    let mut untracked_count = 0u64;
    let mut deleted_count = 0u64;

    // Cap produce workers: gix-features spawn-EAGAIN aborts under panic=abort.
    let status = fuigo_gix_status::with_budgeted_thread_limit(repo.status(gix::progress::Discard)?);
    let iter = status.into_index_worktree_iter(Vec::<BString>::new())?;

    for item_result in iter {
        let item = item_result?;

        let path = match &item {
            Item::Modification {
                rela_path, status, ..
            } => {
                // Check if it's a deletion (file exists in index but not in worktree)
                match status {
                    EntryStatus::Change(Change::Removed) => deleted_count += 1,
                    _ => modified_count += 1,
                }
                rela_path.to_string()
            }
            Item::DirectoryContents { entry, .. } => {
                // DirectoryContents = untracked files from directory walk
                untracked_count += 1;
                entry.rela_path.to_string()
            }
            Item::Rewrite { dirwalk_entry, .. } => {
                // Rewrite = file was renamed (tracked as modified)
                modified_count += 1;
                dirwalk_entry.rela_path.to_string()
            }
        };

        modified.insert(PathBuf::from(path));
    }

    tracing::info!(
        count = modified.len(),
        modified = modified_count,
        untracked = untracked_count,
        deleted = deleted_count,
        "found modified files"
    );

    Ok(ModifiedFilesResult {
        paths: modified,
        report: DirtyFilesReport {
            modified_files: modified_count,
            untracked_files: untracked_count,
            deleted_files: deleted_count,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A git index cut short (a crash mid-write, a full disk) is reported as an error at every length, never a panic.
    #[test]
    fn a_truncated_index_is_an_error_at_every_length() {
        fuigo_test_utils::require_git!();
        use fuigo_test_utils::git::{git_commit_all, init_git_repo};

        let tmp = tempfile::TempDir::new().unwrap();
        init_git_repo(tmp.path());
        std::fs::write(tmp.path().join("f.txt"), "x").unwrap();
        git_commit_all(tmp.path(), "init");
        let index = tmp.path().join(".git/index");
        let whole = std::fs::read(&index).unwrap();
        let mut panicked = Vec::new();
        for len in [1, 12, 19, 20, 31, whole.len() / 2, whole.len() - 1] {
            std::fs::write(&index, &whole[..len]).unwrap();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                get_modified_files(tmp.path())
            })) {
                Ok(Ok(_)) => panic!("a {len}-byte index was read as an index"),
                Ok(Err(error)) if len < 32 => assert!(
                    format!("{error:#}").contains("is damaged"),
                    "{len} bytes: {error:#}"
                ),
                Ok(Err(_)) => {}
                Err(_) => panicked.push(len),
            }
        }
        assert!(
            panicked.is_empty(),
            "gix panicked on index lengths {panicked:?}"
        );
    }
}
