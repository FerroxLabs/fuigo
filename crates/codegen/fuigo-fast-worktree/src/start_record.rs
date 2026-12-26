//! What a worktree held when it was made, so apply can tell the worktree's own changes from content it was given.
//!
//! [`record_start_state`] is the one writer, and every worktree Fuigo makes passes through it: the builder calls it
//! beside the source marker, for every caller of `WorktreeBuilder::create` (sessions, forks, subagents, the CLI); the
//! shell calls it for a `WorktreeCreate` hook's worktree; and a subagent worktree rebuilt from its snapshot gets back
//! the record the snapshot carried.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::path::Path;

use anyhow::{Context, Result};
use git2::{AttrCheckFlags, AttrValue, DiffOptions, Oid, Repository};
use serde::{Deserialize, Serialize};

/// File in a worktree's git directory that holds its [`StartRecord`].
pub const START_RECORD: &str = "fuigo-apply-start";
/// File in a standalone clone's git directory naming the checkout it came from.
pub const SOURCE_MARKER: &str = "fuigo-worktree-source";

/// `head` is the commit the worktree was made at. `files` maps each path that differed from `head` then (the dirty
/// copy of the source checkout) to its blob id and kind, `None` when it was absent.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct StartRecord {
    pub head: String,
    #[serde(default)]
    pub files: HashMap<String, Option<(String, bool)>>,
}

/// A path's git blob id and whether it is a symlink: the kind is kept so a file never matches a link with its text.
pub type Sig = (Oid, bool);

/// A path as git sees it: a symlink is its target text and is never followed.
#[derive(Debug, PartialEq)]
pub struct Entry {
    pub bytes: Vec<u8>,
    pub link: bool,
}

/// The entry at `path`, `None` when nothing is there (a dangling link is still a link, and nothing is below a file);
/// any other error is returned.
pub fn read_entry(path: &Path) -> std::io::Result<Option<Entry>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path)?;
        return Ok(Some(Entry {
            bytes: os_bytes(target.as_os_str()),
            link: true,
        }));
    }
    // Reading a pipe or a device could wait forever
    if !meta.is_file() && !meta.is_dir() {
        return Err(std::io::Error::other("not a regular file"));
    }
    std::fs::read(path).map(|bytes| Some(Entry { bytes, link: false }))
}

#[cfg(unix)]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    std::os::unix::ffi::OsStrExt::as_bytes(s).to_vec()
}

#[cfg(not(unix))]
fn os_bytes(s: &std::ffi::OsStr) -> Vec<u8> {
    s.to_string_lossy().into_owned().into_bytes()
}

/// The signature of `entry`, read from `rel` in `checkout`, with the blob id `git add` would give it: its attributes
/// and `core.autocrlf` apply, so a file that differs from its blob only by the checkout's line endings still matches.
/// A filter program the repository configures (LFS) never runs, so such a file never matches its blob: that gives a
/// conflict, never a skipped change.
pub fn blob_sig(checkout: &Path, rel: &str, entry: &Entry) -> Result<Sig> {
    let raw = Oid::hash_object(git2::ObjectType::Blob, &entry.bytes)?;
    // libgit2's own filters change only carriage returns and expanded `$Id$` keywords
    let filtered = !entry.link
        && (entry.bytes.contains(&b'\r') || entry.bytes.windows(4).any(|w| w == b"$Id:"));
    let id = if filtered {
        filtered_id(checkout, rel).unwrap_or(raw)
    } else {
        raw
    };
    Ok((id, entry.link))
}

fn filtered_id(checkout: &Path, rel: &str) -> Result<Oid> {
    // Opened per file: libgit2 stores the blob it hashes, and this keeps one at a time, in memory, not in the repository
    let repo = Repository::open(checkout)?;
    repo.odb()?.add_new_mempack_backend(1000)?;
    Ok(repo.blob_path(&checkout.join(rel))?)
}

/// Files above this size are hashed in pieces when no filter applies to them.
const STREAM_ABOVE: u64 = 8 << 20;

/// The [`blob_sig`] of what is at `rel` in `checkout`, `None` when nothing is there. A large file is not read into
/// memory, except when a filter may apply to it: a filter needs the whole file.
pub fn sig_at(checkout: &Path, rel: &str) -> Result<Option<Sig>> {
    let path = checkout.join(rel);
    let large = std::fs::symlink_metadata(&path)
        .is_ok_and(|meta| meta.is_file() && meta.len() > STREAM_ABOVE);
    if large && !may_be_filtered(checkout, rel)? {
        let id = Oid::hash_file(git2::ObjectType::Blob, &path)?;
        return Ok(Some((id, false)));
    }
    read_entry(&path)?
        .map(|entry| blob_sig(checkout, rel, &entry))
        .transpose()
}

/// Whether libgit2's own filters could change `rel`: they act only on these attributes and `core.autocrlf`.
fn may_be_filtered(checkout: &Path, rel: &str) -> Result<bool> {
    let repo = Repository::open(checkout)?;
    let attr = |name: &str| {
        repo.get_attr(Path::new(rel), name, AttrCheckFlags::default())
            .map(AttrValue::from_string)
    };
    let unset = |name: &str| matches!(attr(name), Ok(AttrValue::Unspecified));
    // With no attribute asking for it, neither git nor libgit2 converts a file that holds a NUL
    if ["text", "crlf", "eol", "ident"].into_iter().all(unset) {
        let mut start = Vec::new();
        std::fs::File::open(checkout.join(rel))?
            .take(8000)
            .read_to_end(&mut start)?;
        if start.contains(&0) {
            return Ok(false);
        }
    }
    let autocrlf_off = match repo.config()?.get_bool("core.autocrlf") {
        Ok(on) => !on,
        Err(e) => e.code() == git2::ErrorCode::NotFound,
    };
    let same_line_ends = matches!(attr("text"), Ok(AttrValue::False))
        || (autocrlf_off && ["text", "crlf", "eol"].into_iter().all(unset));
    Ok(!(same_line_ends && unset("ident")))
}

/// The changed path of a diff entry; `None` for a submodule pointer, which apply cannot copy.
pub fn delta_path(delta: &git2::DiffDelta<'_>) -> Option<String> {
    let path = delta
        .new_file()
        .path()
        .or_else(|| delta.old_file().path())?;
    let path = path.to_string_lossy().into_owned();
    let gitlink = delta.new_file().mode() == git2::FileMode::Commit
        || delta.old_file().mode() == git2::FileMode::Commit;
    (!path.is_empty() && !gitlink).then_some(path)
}

/// Uncommitted changes against `tree`, staged or not; a new folder is listed file by file.
pub fn dirty_diff<'r>(repo: &'r Repository, tree: &git2::Tree<'_>) -> Result<git2::Diff<'r>> {
    let mut opts = DiffOptions::new();
    opts.include_untracked(true).recurse_untracked_dirs(true);
    Ok(repo.diff_tree_to_workdir_with_index(Some(tree), Some(&mut opts))?)
}

/// How a worktree came to hold what it holds.
pub enum StartState<'a> {
    /// Just made from `source`; `dirty` when it was given the source's uncommitted changes.
    MadeFrom { source: &'a Path, dirty: bool },
    /// Rebuilt from a snapshot commit with this message, which carries the record of the worktree it was taken from.
    Restored { snapshot_message: &'a str },
}

/// Marks the line of a snapshot commit's message that holds the worktree's record.
const SNAPSHOT_LINE: &str = "fuigo-apply-start: ";

/// The line a snapshot of `worktree` adds to its commit message to keep the record, `None` when there is none.
pub(crate) fn snapshot_line(worktree: &Path) -> Option<String> {
    let path = Repository::open(worktree).ok()?.path().join(START_RECORD);
    let record: StartRecord = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some(format!(
        "{SNAPSHOT_LINE}{}\n",
        serde_json::to_string(&record).ok()?
    ))
}

/// Write the [`StartRecord`] of `worktree`. A worktree made from the checkout it applies to gets a fresh one: its
/// state now. When it and its source are both linked worktrees of one repository, or both standalone clones of one
/// checkout (a clone copies its source's marker), it applies where its source does and started from what the source
/// started from: it takes the source's record ([`record_from_source`]), or none. Best effort: without a record apply
/// merges, which is the careful side.
pub fn record_start_state(worktree: &Path, state: StartState<'_>) {
    if let Err(e) = try_record_start_state(worktree, state) {
        tracing::warn!(
            worktree = %worktree.display(),
            error = %e,
            "could not record the worktree's starting state; apply will merge"
        );
    }
}

fn try_record_start_state(worktree: &Path, state: StartState<'_>) -> Result<()> {
    let wt_repo = Repository::open(worktree)?;
    let dest = wt_repo.path().join(START_RECORD);
    // One copied in with a git directory describes another worktree
    match std::fs::remove_file(&dest) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let record = match state {
        StartState::Restored { snapshot_message } => snapshot_message
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(SNAPSHOT_LINE))
            .map(|json| json.as_bytes().to_vec()),
        StartState::MadeFrom { source, dirty } => {
            let source_repo = Repository::discover(source)?;
            let applies_where_source_does = if wt_repo.is_worktree() {
                source_repo.is_worktree()
            } else {
                source_repo.path().join(SOURCE_MARKER).is_file()
            };
            if applies_where_source_does {
                record_from_source(worktree, &source_repo)?
            } else {
                Some(serde_json::to_vec(&current_state(
                    worktree, &wt_repo, dirty,
                )?)?)
            }
        }
    };
    if let Some(record) = record {
        std::fs::write(dest, record)?;
    }
    Ok(())
}

/// The record of the worktree `source_repo`, for the paths that `worktree` holds as that one does. A worktree made
/// without the source's uncommitted changes, or at another commit, was not given the others: they start at the commit.
fn record_from_source(worktree: &Path, source_repo: &Repository) -> Result<Option<Vec<u8>>> {
    let Ok(bytes) = std::fs::read(source_repo.path().join(START_RECORD)) else {
        return Ok(None);
    };
    let source = source_repo.workdir().context("the source is bare")?;
    let mut record: StartRecord = serde_json::from_slice(&bytes)?;
    record.files.retain(|path, _| {
        matches!((sig_at(worktree, path), sig_at(source, path)), (Ok(new), Ok(old)) if new == old)
    });
    Ok(Some(serde_json::to_vec(&record)?))
}

fn current_state(worktree: &Path, repo: &Repository, dirty: bool) -> Result<StartRecord> {
    let head = repo.head()?.peel_to_commit()?;
    let mut record = StartRecord {
        head: head.id().to_string(),
        files: HashMap::new(),
    };
    if dirty {
        for delta in dirty_diff(repo, &head.tree()?)?.deltas() {
            // A nested repository is listed as its folder, which apply does not copy either
            let Some(path) = delta_path(&delta).filter(|p| !p.ends_with('/')) else {
                continue;
            };
            let start = sig_at(worktree, &path)?.map(|(id, link)| (id.to_string(), link));
            record.files.insert(path, start);
        }
    }
    Ok(record)
}
