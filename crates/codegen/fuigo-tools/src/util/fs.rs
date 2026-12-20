//! Filesystem helpers shared across tool implementations.
//!
//! Thin wrappers around `tokio::fs` that add per-call tracing spans and a hard
//! timeout. The timeout guards against hung syscalls on slow or overlayfs-backed
//! filesystems (e.g. Docker overlay mounts), where `canonicalize` or `stat` can
//! block indefinitely. On timeout or error the helpers fall back to safe defaults
//! rather than propagating errors, keeping tool execution unblocked.

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

pub(crate) const FS_SYSCALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Async symlink-resolved path or the input path on failure/timeout.
///
/// Windows-safe canonicalizer: the result is passed through
/// `dunce::simplified` so Windows callers never see verbatim `\\?\` paths.
#[tracing::instrument(name = "fs.canonicalize", skip_all, fields(result))]
pub async fn canonicalize_with_timeout(path: PathBuf) -> PathBuf {
    // dunce-simplified below — blessed wrapper
    #[allow(clippy::disallowed_methods)]
    match tokio::time::timeout(FS_SYSCALL_TIMEOUT, tokio::fs::canonicalize(&path)).await {
        Ok(Ok(canonical)) => {
            tracing::Span::current().record("result", "ok");
            dunce::simplified(&canonical).to_path_buf()
        }
        Ok(Err(e)) => {
            tracing::Span::current().record("result", "error");
            tracing::debug!(error = %e, "canonicalize failed, using original path");
            path
        }
        Err(_elapsed) => {
            tracing::Span::current().record("result", "timeout");
            tracing::warn!(
                "canonicalize timed out after {}s (slow/overlayfs filesystem?), \
                 using original path",
                FS_SYSCALL_TIMEOUT.as_secs()
            );
            path
        }
    }
}

/// Async symlink-resolved path, preserving the `io::Error` on failure.
///
/// Error-preserving sibling of [`canonicalize_with_timeout`] for call sites
/// whose control flow branches on the `io::ErrorKind` (e.g. NotFound driving a
/// unicode-filename fallback or new-file creation), which the error-swallowing
/// helpers cannot express. Like the other blessed wrappers, the Ok result is
/// passed through `dunce::simplified` so Windows callers never see verbatim
/// `\\?\` paths. Deliberately no timeout: a synthetic TimedOut error would
/// change the `ErrorKind`-matching semantics at call sites.
pub(crate) async fn try_canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    // dunce-simplified below — blessed wrapper
    #[allow(clippy::disallowed_methods)]
    tokio::fs::canonicalize(path)
        .await
        .map(|p| dunce::simplified(&p).to_path_buf())
}

/// OS-specific special characters that appear in generated filenames but that
/// models will never produce. Each entry maps a Unicode character to its ASCII
/// equivalent.
///
/// Separate from [`CONFUSABLE_MAP`] intentionally: CONFUSABLE_MAP is for file
/// *content* matching in `search_replace`, where characters like U+202F may be
/// legitimate. This map targets OS-generated filenames where the model can
/// never produce the exact character.
const FILENAME_SPECIAL_CHARACTER_MAP: &[(char, char)] = &[
    ('\u{202F}', ' '), // narrow no-break space (macOS screenshot/recording filenames)
    ('\u{00A0}', ' '), // no-break space
];

fn normalize_filename(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match FILENAME_SPECIAL_CHARACTER_MAP
            .iter()
            .find(|(from, _)| *from == c)
        {
            Some((_, replacement)) => out.push(*replacement),
            None => out.push(c),
        }
    }
    out
}

/// Result of a successful unicode-aware filename fallback resolution.
#[derive(Debug, Clone)]
pub struct UnicodePathMatch {
    /// The actual path on disk (with the original unicode characters).
    pub resolved_path: PathBuf,
    /// A note explaining what happened, suitable for appending to tool output.
    pub note: String,
}

/// When `path` does not exist, scan its parent directory for a file whose name
/// matches after normalizing unicode whitespace (e.g. U+202F → ASCII space).
///
/// macOS uses U+202F (narrow no-break space) before AM/PM in screenshot and
/// screen recording filenames. Models always produce regular U+0020 spaces,
/// so direct path lookups fail. This fallback bridges the gap.
///
/// Returns `None` if:
/// - the path already exists (caller should not have called this),
/// - the parent directory cannot be read,
/// - no entry matches after normalization,
/// - multiple entries match (ambiguous).
#[tracing::instrument(name = "fs.unicode_path_fallback", skip_all, fields(result))]
pub async fn try_resolve_unicode_filename(path: &Path) -> Option<UnicodePathMatch> {
    tokio::time::timeout(FS_SYSCALL_TIMEOUT, try_resolve_unicode_filename_inner(path))
        .await
        .unwrap_or_else(|_| {
            tracing::warn!(
                "unicode filename fallback timed out after {}s",
                FS_SYSCALL_TIMEOUT.as_secs()
            );
            None
        })
}

/// Edit-tool variant of [`try_resolve_unicode_filename`]: a look-alike match
/// is used only when it is a regular file, never a symlink. The write
/// permission check judges the typed path, so following a symlink here would
/// write to a file that check never saw.
pub async fn try_resolve_unicode_filename_for_edit(path: &Path) -> Option<UnicodePathMatch> {
    let found = try_resolve_unicode_filename(path).await?;
    let meta = tokio::fs::symlink_metadata(&found.resolved_path)
        .await
        .ok()?;
    meta.file_type().is_file().then_some(found)
}

/// The entries `list` yields whose normalised name is `normalized_target`; `None` when `file_name` itself is there, the
/// listing cannot be opened, or `stop` is cancelled. Blocking; reads nothing more once `stop` is cancelled.
fn scan_look_alikes<I: Iterator<Item = std::io::Result<std::fs::DirEntry>>>(
    list: impl FnOnce() -> std::io::Result<I>,
    file_name: &str,
    normalized_target: &str,
    stop: &CancellationToken,
) -> Option<Vec<PathBuf>> {
    if stop.is_cancelled() {
        return None;
    }
    let mut entries = list().ok()?;
    let mut matches = Vec::new();
    loop {
        if stop.is_cancelled() {
            return None;
        }
        let Some(Ok(entry)) = entries.next() else {
            break;
        };
        let entry_name = entry.file_name();
        let Some(entry_name) = entry_name.to_str() else {
            continue;
        };
        if entry_name == file_name {
            tracing::Span::current().record("result", "exact_match_exists");
            return None;
        }
        // Allocate only for a name that normalising changes.
        let special = |c| {
            FILENAME_SPECIAL_CHARACTER_MAP
                .iter()
                .any(|(from, _)| *from == c)
        };
        let matched = if entry_name.contains(special) {
            normalize_filename(entry_name) == normalized_target
        } else {
            entry_name == normalized_target
        };
        if matched {
            matches.push(entry.path());
        }
    }
    Some(matches)
}

async fn try_resolve_unicode_filename_inner(path: &Path) -> Option<UnicodePathMatch> {
    let parent = path.parent()?.to_path_buf();
    resolve_look_alike(path, move || std::fs::read_dir(parent)).await
}

/// `list` opens the listing of `path`'s parent; it runs on the blocking pool, and only when a look-alike is possible.
async fn resolve_look_alike<I: Iterator<Item = std::io::Result<std::fs::DirEntry>>>(
    path: &Path,
    list: impl FnOnce() -> std::io::Result<I> + Send + 'static,
) -> Option<UnicodePathMatch> {
    let file_name = path.file_name()?.to_str()?;

    let normalized_target = normalize_filename(file_name);

    // Two names that normalise alike differ only where a replacement character stands, so a target without one has no
    // look-alike: do not list the parent, which can be huge.
    let replacement = |c| {
        FILENAME_SPECIAL_CHARACTER_MAP
            .iter()
            .any(|(_, to)| *to == c)
    };
    if !normalized_target.contains(replacement) {
        tracing::Span::current().record("result", "no_match");
        return None;
    }

    // Cancelled when this future is dropped, so a scan nobody waits for frees its pool thread.
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    let name = file_name.to_owned();
    let span = tracing::Span::current();
    let matches = tokio::task::spawn_blocking(move || {
        span.in_scope(|| scan_look_alikes(list, &name, &normalized_target, &stop))
    })
    .await
    .ok()??;

    if matches.len() == 1 {
        let matched = &matches[0];
        let matched_name = matched.file_name().and_then(|n| n.to_str()).unwrap_or("?");

        // zip is safe: FILENAME_SPECIAL_CHARACTER_MAP is (char, char) so
        // every replacement preserves char count.
        let differing_chars: Vec<String> = matched_name
            .chars()
            .zip(file_name.chars())
            .filter(|(a, b)| a != b)
            .map(|(actual, _)| format!("U+{:04X}", actual as u32))
            .collect();

        let chars_list = if differing_chars.is_empty() {
            String::new()
        } else {
            format!(" ({})", differing_chars.join(", "))
        };

        let note = format!(
            "The specified filename did not exist exactly as given. A file was found \
             by normalizing Unicode characters{chars_list} to their ASCII equivalents. \
             The actual filename is: {matched_name}\n\
             For shell commands referencing this file, use glob patterns to avoid the mismatch.",
        );

        tracing::Span::current().record("result", "resolved");
        tracing::info!(
            original = %path.display(),
            resolved = %matched.display(),
            "unicode filename fallback resolved path"
        );

        Some(UnicodePathMatch {
            resolved_path: matched.clone(),
            note,
        })
    } else {
        let label = if matches.is_empty() {
            "no_match"
        } else {
            "ambiguous"
        };
        tracing::Span::current().record("result", label);
        None
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn canonicalize_falls_back_on_nonexistent_path() {
        let path = PathBuf::from("/nonexistent/path/that/does/not/exist");
        let result = canonicalize_with_timeout(path.clone()).await;
        assert_eq!(result, path);
    }

    // ── try_resolve_unicode_filename ───────────────────────────────────

    #[cfg(unix)]
    #[tokio::test]
    async fn a45_edit_fallback_refuses_a_symlinked_look_alike() {
        let dir = tempfile::tempdir().unwrap();
        let protected = dir.path().join("protected.toml");
        tokio::fs::write(&protected, b"x").await.unwrap();
        std::os::unix::fs::symlink(&protected, dir.path().join("notes\u{202F}1.md")).unwrap();
        tokio::fs::write(dir.path().join("plain\u{202F}2.md"), b"y")
            .await
            .unwrap();
        let typed_link = dir.path().join("notes 1.md");
        assert!(try_resolve_unicode_filename(&typed_link).await.is_some());
        assert!(
            try_resolve_unicode_filename_for_edit(&typed_link)
                .await
                .is_none()
        );
        let typed_plain = dir.path().join("plain 2.md");
        assert!(
            try_resolve_unicode_filename_for_edit(&typed_plain)
                .await
                .is_some()
        );
    }

    #[tokio::test]
    async fn unicode_fallback_resolves_nnbsp_filename() {
        let dir = tempfile::tempdir().unwrap();
        // Create a file with U+202F (narrow no-break space) before "PM"
        let actual_name = "Screenshot 2026-03-20 at 12.37.23\u{202F}PM.png";
        let actual_path = dir.path().join(actual_name);
        tokio::fs::write(&actual_path, b"img").await.unwrap();

        // Model provides the same name with regular space
        let model_name = "Screenshot 2026-03-20 at 12.37.23 PM.png";
        let model_path = dir.path().join(model_name);

        let result = try_resolve_unicode_filename(&model_path).await;
        assert!(result.is_some(), "should resolve via unicode fallback");
        let m = result.unwrap();
        assert_eq!(m.resolved_path, actual_path);
        assert!(m.note.contains("U+202F"));
        assert!(m.note.contains(actual_name));
    }

    #[tokio::test]
    async fn unicode_fallback_resolves_nbsp_filename() {
        let dir = tempfile::tempdir().unwrap();
        let actual_name = "doc\u{00A0}final.txt";
        let actual_path = dir.path().join(actual_name);
        tokio::fs::write(&actual_path, b"txt").await.unwrap();

        let model_name = "doc final.txt";
        let model_path = dir.path().join(model_name);

        let result = try_resolve_unicode_filename(&model_path).await;
        assert!(result.is_some());
        assert_eq!(result.unwrap().resolved_path, actual_path);
    }

    #[tokio::test]
    async fn unicode_fallback_returns_none_for_exact_match() {
        let dir = tempfile::tempdir().unwrap();
        let name = "normal file.txt";
        let path = dir.path().join(name);
        tokio::fs::write(&path, b"ok").await.unwrap();

        let result = try_resolve_unicode_filename(&path).await;
        assert!(result.is_none(), "exact match should return None");
    }

    #[tokio::test]
    async fn unicode_fallback_returns_none_for_no_match() {
        let dir = tempfile::tempdir().unwrap();
        tokio::fs::write(dir.path().join("other.txt"), b"x")
            .await
            .unwrap();

        let model_path = dir.path().join("nonexistent.txt");
        let result = try_resolve_unicode_filename(&model_path).await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn unicode_fallback_returns_none_for_ambiguous() {
        let dir = tempfile::tempdir().unwrap();
        // Two files that normalize to the same ASCII name
        let a = dir.path().join("file\u{202F}name.txt");
        let b = dir.path().join("file\u{00A0}name.txt");
        tokio::fs::write(&a, b"a").await.unwrap();
        tokio::fs::write(&b, b"b").await.unwrap();

        let model_path = dir.path().join("file name.txt");
        let result = try_resolve_unicode_filename(&model_path).await;
        assert!(result.is_none(), "ambiguous matches should return None");
    }

    #[tokio::test]
    async fn unicode_fallback_returns_none_for_nonexistent_parent() {
        let path = PathBuf::from("/nonexistent/dir/Screenshot 2026-03-20 at 12.37.23 PM.png");
        let result = try_resolve_unicode_filename(&path).await;
        assert!(result.is_none());
    }

    /// R-186: the look-alike fallback runs on every read of a missing name, and a listing of a huge parent directory
    /// outlasted the permission check's 5 s, which then refused the read. A name that cannot have a look-alike never
    /// lists its parent.
    #[tokio::test]
    async fn a_missing_name_without_a_space_never_lists_its_parent() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        // A name with a space lists the parent, so the flag does count.
        for (name, lists) in [("missing-file.txt", false), ("missing file.txt", true)] {
            let listed = std::sync::Arc::new(AtomicBool::new(false));
            let (parent, seen) = (dir.path().to_path_buf(), listed.clone());
            let found = resolve_look_alike(&dir.path().join(name), move || {
                seen.store(true, Ordering::SeqCst);
                std::fs::read_dir(parent)
            })
            .await;
            assert!(found.is_none());
            assert_eq!(listed.load(Ordering::SeqCst), lists, "{name}");
        }
    }

    /// Every mapped character, on disk or typed by the model, still finds the file.
    #[tokio::test]
    async fn every_mapped_character_resolves_on_disk_and_as_typed() {
        for (special, ascii) in FILENAME_SPECIAL_CHARACTER_MAP {
            for (on_disk, typed) in [(special, ascii), (ascii, special)] {
                let dir = tempfile::tempdir().unwrap();
                let actual = dir.path().join(format!("a{on_disk}b.txt"));
                std::fs::write(&actual, b"x").unwrap();
                let found =
                    try_resolve_unicode_filename(&dir.path().join(format!("a{typed}b.txt"))).await;
                assert_eq!(
                    found.map(|m| m.resolved_path),
                    Some(actual),
                    "{on_disk:?} on disk, {typed:?} typed"
                );
            }
        }
    }

    /// A caller that stops waiting (a timeout drops the future) ends the blocking scan: the worker, held inside its first
    /// read while the future is dropped, reads no second entry and returns.
    #[tokio::test]
    async fn an_abandoned_scan_ends_its_worker() {
        use futures::FutureExt as _;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("other.txt"), b"x").unwrap();
        let reads = std::sync::Arc::new(AtomicUsize::new(0));
        let (reading, first_read) = mpsc::channel::<()>();
        let (open_gate, gate) = mpsc::channel::<()>();
        // Dropped with the listing, when the worker's scan returns.
        let (worker, worker_ended) = mpsc::channel::<()>();
        let (parent, count) = (dir.path().to_path_buf(), reads.clone());
        let list = move || {
            Ok(std::iter::from_fn(move || {
                let _held_by_the_worker = &worker;
                if count.fetch_add(1, Ordering::SeqCst) == 0 {
                    reading.send(()).unwrap();
                    gate.recv().unwrap();
                }
                // Three entries, so a scan that ignores its token fails the count below instead of never ending.
                (count.load(Ordering::SeqCst) <= 3)
                    .then(|| std::fs::read_dir(&parent).unwrap().next().unwrap())
            }))
        };
        let path = dir.path().join("a b.txt");
        let mut scan = Box::pin(resolve_look_alike(&path, list));
        assert!((&mut scan).now_or_never().is_none());
        first_read.recv().unwrap();
        drop(scan);
        open_gate.send(()).unwrap();
        assert_eq!(worker_ended.recv(), Err(mpsc::RecvError));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    /// A scan cancelled before it starts opens no listing, and has no (partial) result.
    #[test]
    fn a_cancelled_scan_never_opens_the_listing() {
        let stop = CancellationToken::new();
        stop.cancel();
        let list = || -> std::io::Result<std::fs::ReadDir> { panic!("listed after the cancel") };
        assert_eq!(scan_look_alikes(list, "a b.txt", "a b.txt", &stop), None);
    }
}
