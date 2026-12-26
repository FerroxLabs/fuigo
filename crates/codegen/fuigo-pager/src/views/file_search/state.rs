//! File search state: owns the fuzzy matcher daemon, results, and dropdown state.
//!
//! This is the core engine for @-completion. It manages:
//! - A background [`FuzzyFileMatcherDaemon`] that walks the directory tree
//! - The current [`AtContext`] (parsed from prompt text and cursor)
//! - Cached fuzzy match results (polled on tick)
//! - Dropdown selection state (selected index, scroll offset)
//! - Text replacement logic when a result is accepted

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fuigo_workspace::file_system::{
    FuzzyFileMatcher, FuzzyFileMatcherDaemon, FuzzyMatchResult, FuzzyMatcherDaemonResults,
};

use super::context::{self, AtContext, normalize_display_path};

/// `[ui] at_picker_outside_workspace`: whether an `@` path starting `/`, `~/` or `../` lists files from that folder.
/// On by default; the event loop seeds it from the config at startup.
static OUTSIDE_WORKSPACE_LISTING: AtomicBool = AtomicBool::new(true);

pub fn set_outside_workspace_listing(enabled: bool) {
    OUTSIDE_WORKSPACE_LISTING.store(enabled, Ordering::Relaxed);
}

pub fn outside_workspace_listing() -> bool {
    OUTSIDE_WORKSPACE_LISTING.load(Ordering::Relaxed)
}

/// Most entries read from one outside folder; keeps a huge directory from stalling a keystroke.
const OUTSIDE_SCAN_LIMIT: usize = 5000;

/// List the folder an outside-workspace `@` query points into (`/..`, `~/..`, `../..`), filtered by the name typed after the last `/`.
///
/// This is a plain, non-recursive directory listing for the picker only.
/// It reads names, never file contents, and attaching a file still goes through the normal `@` expansion on send.
/// Entries show the path as typed (`~/notes/a.md`), directories first, name matches that start with the typed text before other matches.
/// Dotfiles appear only in hidden mode (`@!`) or when the typed name starts with `.`.
#[cfg(test)]
fn list_outside(
    root: &Path,
    home: Option<&Path>,
    query: &str,
    hidden: bool,
) -> Vec<FuzzyMatchResult> {
    list_outside_cached(root, home, query, hidden, &mut None)
}

/// One outside folder's entries (name, is a directory), read once while the picker stays in that folder.
type OutsideListing = (PathBuf, Vec<(String, bool)>);

/// [`list_outside`], reading the folder only when it differs from the one in `cache`: typing a name filters the
/// cached entries instead of reading the folder on the input thread at every keystroke.
fn list_outside_cached(
    root: &Path,
    home: Option<&Path>,
    query: &str,
    hidden: bool,
    cache: &mut Option<OutsideListing>,
) -> Vec<FuzzyMatchResult> {
    let split = query.rfind(context::is_path_separator).map_or(0, |i| i + 1);
    let (dir_part, name_part) = query.split_at(split);
    let home_rest = dir_part
        .strip_prefix("~/")
        .or_else(|| dir_part.strip_prefix("~\\").filter(|_| cfg!(windows)));
    let dir = if let Some(rest) = home_rest {
        match home {
            Some(home) => home.join(rest),
            None => return Vec::new(),
        }
    } else if dir_part.starts_with('/') || Path::new(dir_part).is_absolute() {
        PathBuf::from(dir_part)
    } else {
        root.join(dir_part)
    };
    if cache.as_ref().is_none_or(|(cached, _)| *cached != dir) {
        let Ok(read) = std::fs::read_dir(&dir) else {
            *cache = None;
            return Vec::new();
        };
        let entries = read
            .take(OUTSIDE_SCAN_LIMIT)
            .flatten()
            .map(|entry| {
                let is_dir = entry.file_type().is_ok_and(|t| t.is_dir())
                    || entry.file_type().is_ok_and(|t| t.is_symlink()) && entry.path().is_dir();
                (entry.file_name().to_string_lossy().into_owned(), is_dir)
            })
            .collect();
        *cache = Some((dir, entries));
    }
    let Some((_, entries)) = cache.as_ref() else {
        return Vec::new();
    };
    let needle = name_part.to_lowercase();
    let show_dot = hidden || name_part.starts_with('.');
    let mut rows: Vec<(bool, bool, String, bool)> = Vec::new();
    for (name, is_dir) in entries {
        if name.starts_with('.') && !show_dot {
            continue;
        }
        let lower = name.to_lowercase();
        if !lower.contains(&needle) {
            continue;
        }
        rows.push((!lower.starts_with(&needle), !is_dir, name.clone(), *is_dir));
    }
    rows.sort();
    rows.into_iter()
        .take(MATCHER_TOP_K)
        .map(|(_, _, name, is_dir)| FuzzyMatchResult {
            path: nucleo::Utf32String::from(format!("{dir_part}{name}")),
            is_dir,
            ..Default::default()
        })
        .collect()
}

/// Top-K results to request from the fuzzy matcher.
const MATCHER_TOP_K: usize = 1000;

/// Whether a new query should restart the daemon's directory walk.
enum RestartWalk {
    /// Reuse the current walk (query changed but hidden mode did not).
    Keep,
    /// Restart the walk, including or excluding hidden entries.
    Restart { hidden: bool },
}

/// Replacement to apply to the prompt text after accepting a fuzzy result.
#[derive(Debug, Clone)]
pub struct FileSearchReplacement {
    /// Byte range in the prompt text to replace (excludes the `@`).
    pub range: std::ops::Range<usize>,
    /// Replacement text (the normalized path, possibly with trailing space or `/`).
    pub text: String,
    /// Where to place the cursor after replacement.
    pub cursor: usize,
    /// Whether the @-context should be cleared (an already-present directory was committed).
    pub dismiss: bool,
}

/// Build accepted directory replacement text: append `/` for drill-down and a trailing space when the token ends the prompt.
fn accept_text(path: &str, at_end: bool) -> String {
    let mut text = path.to_owned();
    text.push('/');
    if at_end {
        text.push(' ');
    }
    text
}

/// The query as the matcher has to see it.
fn matcher_needle(query: &str, windows: bool) -> Cow<'_, str> {
    // Stored paths use `\` on Windows, and the matcher takes `/` literally
    if windows {
        Cow::Owned(query.replace('/', "\\"))
    } else {
        Cow::Borrowed(query)
    }
}

/// File search state for @-completion.
pub struct FileSearchState {
    /// Directory the matcher walks.
    /// Mirrors the daemon's root (otherwise moved into its worker thread) so callers can see where `@`-completion is currently pointed.
    root: PathBuf,
    /// Background fuzzy matcher daemon, built lazily on first @-use.
    /// Eager construction spawns the nucleo pool and walker threads even in sessions that never open @-search.
    /// Deferring it moves that thread spawn, and its EAGAIN risk, to first use rather than removing it.
    daemon: Option<FuzzyFileMatcherDaemon>,
    /// Test-only count of daemon builds, to prove reuse (no drop-and-rebuild).
    #[cfg(test)]
    daemon_builds: usize,
    /// Latest results snapshot from the daemon.
    results: FuzzyMatcherDaemonResults,
    /// Current @-context (if cursor is inside an @-token).
    context: Option<AtContext>,
    /// Selected index in the dropdown list (keyboard-driven).
    selected: usize,
    /// Hovered index in the dropdown list (mouse-driven).
    /// `None` when the mouse is not over any item.
    hovered: Option<usize>,
    /// Scroll offset for the dropdown list.
    scroll_offset: usize,
    /// The stale-result fence: `poll` accepts only a snapshot the daemon published after receiving every request counted
    /// here (see `FuzzyFileMatcherDaemon::sent`).
    min_answered: usize,
    /// The query the current `results` were computed for was replaced and the matcher has not answered yet.
    /// The old list stays drawn (no flicker) but is not accepted from.
    results_stale: bool,
    /// Matcher query last handed to the daemon, to tell a new query from a repeated one.
    last_query: Option<String>,
    /// Directory being drilled into; keeps the @-token alive when its name has whitespace (`my dir`).
    /// Self-validating: applies only while the path matches.
    drill_prefix: Option<String>,
    /// The current results are a direct folder listing outside the workspace, not the matcher's.
    /// While set, `poll` leaves them alone and the daemon is not queried.
    outside: bool,
    /// The outside folder last listed, reused while the query stays in it.
    outside_listing: Option<OutsideListing>,
}

impl FileSearchState {
    /// Create a new file search state rooted at the given path.
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            daemon: None,
            #[cfg(test)]
            daemon_builds: 0,
            results: FuzzyMatcherDaemonResults::default(),
            context: None,
            selected: 0,
            hovered: None,
            scroll_offset: 0,
            min_answered: 0,
            results_stale: false,
            last_query: None,
            drill_prefix: None,
            outside: false,
            outside_listing: None,
        }
    }

    /// Point @-completion at a new tree (e.g. after worktree creation).
    ///
    /// Drops any built daemon; the next @-use rebuilds it lazily against `root`.
    pub fn retarget(&mut self, root: &Path) {
        *self = Self::new(root);
    }

    /// The directory the matcher currently walks (the `@`-completion root).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The fuzzy matcher daemon, built lazily on first use.
    ///
    /// The first `@`-keystroke pays a one-time cost on the UI thread: building the daemon spawns the nucleo matcher pool and the walker.
    fn ensure_daemon(&mut self) -> &mut FuzzyFileMatcherDaemon {
        if self.daemon.is_none() {
            let daemon =
                FuzzyFileMatcherDaemon::new(FuzzyFileMatcher::new(&self.root), MATCHER_TOP_K);
            self.daemon = Some(daemon);
            #[cfg(test)]
            {
                self.daemon_builds += 1;
            }
        }
        self.daemon.as_mut().expect("daemon built above")
    }

    /// Point the daemon (building it if needed) at `query`, optionally restarting the directory walk, then reset dropdown selection and scroll.
    ///
    /// The matcher never filters to directories only: a trailing `/` scopes the query to a folder without hiding that folder's files.
    fn start_query(&mut self, restart: RestartWalk, query: &str, windows: bool) {
        let query = &*matcher_needle(query, windows);
        let daemon = self.ensure_daemon();
        if let RestartWalk::Restart { hidden } = restart {
            daemon.restart_walk(hidden);
        }
        daemon.set_query(query, false);
        // Only an answer to this query is accepted from here on (see `min_answered`).
        self.min_answered = daemon.sent();
        // A different query (or a restarted walk) makes the list on screen the previous answer
        if self.last_query.as_deref() != Some(query)
            || matches!(restart, RestartWalk::Restart { .. })
        {
            self.results_stale = true;
        }
        self.last_query = Some(query.to_owned());
        self.selected = 0;
        self.hovered = None;
        self.scroll_offset = 0;
    }

    // ── Visibility ──────────────────────────────────────────────────────

    /// Whether the dropdown should be visible.
    pub fn is_visible(&self) -> bool {
        self.context.is_some() && !self.results.topk.is_empty()
    }

    /// The current @-context, if any.
    pub fn context(&self) -> Option<&AtContext> {
        self.context.as_ref()
    }

    /// The current results snapshot.
    pub fn results(&self) -> &FuzzyMatcherDaemonResults {
        &self.results
    }

    /// Currently selected index in the results.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Scroll offset for the dropdown.
    pub fn scroll_offset(&self) -> usize {
        self.scroll_offset
    }

    /// Currently hovered index (mouse-driven), if any.
    pub fn hovered(&self) -> Option<usize> {
        self.hovered
    }

    /// Set the hovered index. Returns `true` if changed.
    pub fn set_hovered(&mut self, index: Option<usize>) -> bool {
        let clamped = index.filter(|&i| i < self.results.topk.len());
        let changed = clamped != self.hovered;
        self.hovered = clamped;
        changed
    }

    /// Whether the current query is in directory-only mode.
    pub fn is_dir_mode(&self) -> bool {
        self.context.as_ref().is_some_and(|c| c.is_dir_mode())
    }

    // ── Context updates ─────────────────────────────────────────────────

    /// Anchor (or clear) the drilled directory for whitespace-aware detection.
    pub fn set_drill_prefix(&mut self, prefix: Option<String>) {
        self.drill_prefix = prefix;
    }

    /// Recompute the @-context from the current prompt text and cursor position.
    ///
    /// Called after every text change or cursor movement.
    pub fn update_context(&mut self, text: &str, cursor: usize) {
        self.update_context_with(text, cursor, outside_workspace_listing());
    }

    /// [`Self::update_context`] with the outside-workspace listing switch passed in.
    pub(crate) fn update_context_with(&mut self, text: &str, cursor: usize, outside_enabled: bool) {
        self.update_context_for(text, cursor, outside_enabled, cfg!(windows));
    }

    fn update_context_for(
        &mut self,
        text: &str,
        cursor: usize,
        outside_enabled: bool,
        windows: bool,
    ) {
        let new_ctx = context::detect_with_drill(text, cursor, self.drill_prefix.as_deref());

        // An outside folder (`@~/`, `@/`, `@../`) is listed directly, so the workspace matcher is left alone
        if outside_enabled
            && let Some(ctx) = &new_ctx
            && context::is_outside_query(ctx.matcher_query())
        {
            let home = fuigo_dirs::home_dir();
            self.results = FuzzyMatcherDaemonResults {
                topk: Arc::from(list_outside_cached(
                    &self.root,
                    home.as_deref(),
                    ctx.matcher_query(),
                    ctx.is_hidden_mode(),
                    &mut self.outside_listing,
                )),
                num_items: 0,
                status: Default::default(),
                generation: 0,
                answered: 0,
            };
            self.outside = true;
            self.results_stale = false;
            self.last_query = None;
            self.selected = 0;
            self.hovered = None;
            self.scroll_offset = 0;
            self.context = new_ctx;
            return;
        }
        // Coming back from an outside listing is a fresh entry into the workspace matcher
        let was_outside = std::mem::take(&mut self.outside);
        // A later visit reads the folder again
        self.outside_listing = None;
        if was_outside {
            self.context = None;
            self.results = FuzzyMatcherDaemonResults::default();
        }

        match (&self.context, &new_ctx) {
            (None, Some(ctx)) => {
                // Fresh `@` token is never a drill; drop any stale anchor
                self.drill_prefix = None;
                // Entering @-mode always restarts the walk.
                self.start_query(
                    RestartWalk::Restart {
                        hidden: ctx.is_hidden_mode(),
                    },
                    ctx.matcher_query(),
                    windows,
                );
            }
            (Some(old), Some(new)) => {
                // Drop a stale anchor once the @-token's path content no longer starts with it (e.g. undo/paste reverted the drill).
                // It then can't silently re-match on a later edit
                let anchor_stale = self.drill_prefix.as_deref().is_some_and(|prefix| {
                    !text
                        .get(new.path_range().start..)
                        .is_some_and(|rest| rest.starts_with(prefix))
                });
                if anchor_stale {
                    self.drill_prefix = None;
                }
                // Staying in @-mode only re-walks when hidden mode toggled.
                let restart = if old.is_hidden_mode() != new.is_hidden_mode() {
                    RestartWalk::Restart {
                        hidden: new.is_hidden_mode(),
                    }
                } else {
                    RestartWalk::Keep
                };
                self.start_query(restart, new.matcher_query(), windows);
            }
            (Some(_), None) => {
                // Leaving @-mode: clear results and the drill anchor.
                self.context = None;
                self.drill_prefix = None;
                self.results = FuzzyMatcherDaemonResults::default();
                self.results_stale = false;
                self.last_query = None;
                return;
            }
            (None, None) => return,
        }

        self.context = new_ctx;
        // Both @-mode arms build the daemon via `start_query`, so an active context implies a built daemon
        debug_assert!(self.context.is_none() || self.daemon.is_some());
    }

    /// Clear the context (e.g., on Esc).
    pub fn clear_context(&mut self) {
        self.outside = false;
        self.context = None;
        self.drill_prefix = None;
        self.results = FuzzyMatcherDaemonResults::default();
        self.results_stale = false;
        self.last_query = None;
        // A later visit reads the folder again
        self.outside_listing = None;
    }

    // ── Tick / polling ──────────────────────────────────────────────────

    /// Poll the daemon for new results. Returns `true` if results changed.
    ///
    /// Call this on every tick (~4ms) while the dropdown is potentially visible.
    pub fn poll(&mut self) -> bool {
        if self.context.is_none() || self.outside {
            return false;
        }

        // Never build the daemon on the poll path: no daemon means no results yet.
        let Some(daemon) = self.daemon.as_ref() else {
            return false;
        };
        let results = daemon.get();
        self.apply(results)
    }

    /// Take a daemon snapshot if it answers the current query. Returns `true` if the list changed.
    fn apply(&mut self, results: FuzzyMatcherDaemonResults) -> bool {
        if Arc::ptr_eq(&results.topk, &self.results.topk) {
            // The matcher answered the current query with the very list already shown: it is current
            if self.results_stale && results.answered >= self.min_answered && results.status.done {
                self.results_stale = false;
            }
            return false;
        }

        // Avoid flickering: skip empty intermediate results unless matching is done.
        if !results.topk.is_empty() || results.status.done {
            // Skip answers to earlier queries (e.g., from a previous @-context).
            if results.answered >= self.min_answered {
                self.results = results;
                self.results_stale = false;
                if !self.results.topk.is_empty() {
                    self.selected = self.selected.min(self.results.topk.len() - 1);
                }
                return true;
            }
        }

        false
    }

    // ── Navigation ──────────────────────────────────────────────────────

    /// Move selection by `delta` items (negative is up, positive is down).
    pub fn move_selection(&mut self, delta: isize) {
        let len = self.results.topk.len();
        if len == 0 {
            return;
        }
        let max_idx = len - 1;
        let current = self.selected.min(max_idx);
        self.selected = (current as isize + delta).clamp(0, max_idx as isize) as usize;
    }

    /// Move selection by a page (half of visible height).
    pub fn page_move(&mut self, delta: isize, visible_rows: usize) {
        let half = (visible_rows / 2).max(1) as isize;
        self.move_selection(delta * half);
    }

    /// Ensure the selected item is visible in the dropdown viewport.
    pub fn ensure_visible(&mut self, visible_rows: usize) {
        if visible_rows == 0 {
            return;
        }
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible_rows {
            self.scroll_offset = self.selected + 1 - visible_rows;
        }
    }

    // ── Selection / replacement ─────────────────────────────────────────

    /// Select the hovered item (for click-to-accept).
    /// Returns `true` if there was a valid hovered item to select.
    pub fn select_hovered(&mut self) -> bool {
        if let Some(idx) = self.hovered
            && !self.results_stale
            && idx < self.results.topk.len()
        {
            self.selected = idx;
            return true;
        }
        false
    }

    /// Get the currently selected fuzzy match result.
    pub fn selected_result(&self) -> Option<&FuzzyMatchResult> {
        if self.results_stale {
            return None;
        }
        self.results.topk.get(self.selected)
    }

    /// Compute the text replacement for accepting the currently selected directory (drill-down acceptance).
    ///
    /// Pure query.
    /// `dismiss` reports whether the caller should clear the context.
    /// A directory whose `/`-append matches text already present is committed (dismiss); otherwise the caller drills in and stays open.
    /// The `src` parameter is the full prompt text, needed to detect that no-op `/`-append.
    pub fn try_replace(&self, src: &str) -> Option<FileSearchReplacement> {
        self.try_replace_for(src, cfg!(windows))
    }

    fn try_replace_for(&self, src: &str, windows: bool) -> Option<FileSearchReplacement> {
        let ctx = self.context.as_ref()?;
        if self.results_stale {
            return None;
        }
        let res = self.results.topk.get(self.selected)?;

        // Dir-only contract: this always appends `/`, so it is valid only for a directory chosen in dir mode
        // Enforce it here so a file-selection caller can never emit `some/file.rs/`
        if !res.is_dir || !ctx.is_dir_mode_for(windows) {
            return None;
        }

        // Replace only the path portion of the @-token (preserving `@` and any hidden-mode `!` marker)
        // See `AtContext::path_range`
        let range = ctx.path_range();
        let path = normalize_display_path(&res.path.to_string()).to_owned();
        let at_end = range.end == src.len();

        // A `/`-append that matches text already present commits the dir and dismisses; otherwise it drills in and stays open
        let no_op = src
            .get(range.clone())
            .and_then(|typed| typed.strip_suffix(|c| context::is_path_separator_for(c, windows)))
            == Some(path.as_str());
        let text = accept_text(&path, no_op && at_end);

        // Cursor sits just past the emitted text (after the trailing `/`).
        let mut cursor = range.start + text.len();
        // A committed dir that is not at the prompt end keeps its existing terminator (whitespace, `,`, or `;`, possibly multibyte)
        // See `context::detect`
        // Step past that one char so typing resumes after the directory
        if no_op && !at_end {
            cursor += src[range.end..].chars().next().map_or(1, char::len_utf8);
        }

        Some(FileSearchReplacement {
            text,
            range,
            cursor,
            dismiss: no_op,
        })
    }

    /// Number of result items.
    pub fn result_count(&self) -> usize {
        self.results.topk.len()
    }

    /// Total items the matcher knows about (for "k/n" display).
    pub fn total_items(&self) -> usize {
        self.results.num_items
    }

    /// Test-only: install a fake context and results snapshot so tests can drive acceptance flows without the background fuzzy daemon.
    ///
    /// Closes the fence so no in-flight real daemon poll can clobber the seeded state.
    #[cfg(test)]
    pub(crate) fn set_test_state(
        &mut self,
        context: AtContext,
        results: Vec<FuzzyMatchResult>,
        selected: usize,
    ) {
        self.last_query = Some(context.matcher_query().to_owned());
        self.context = Some(context);
        self.results = FuzzyMatcherDaemonResults {
            topk: Arc::from(results),
            num_items: 0,
            status: Default::default(),
            generation: 0,
            answered: 0,
        };
        self.min_answered = usize::MAX;
        self.results_stale = false;
        self.selected = selected;
    }

    /// Test-only observable state: whether the lazy daemon has been built yet.
    #[cfg(test)]
    pub(crate) fn daemon_is_built(&self) -> bool {
        self.daemon.is_some()
    }

    /// Test-only observable state: how many times the lazy daemon has been built.
    #[cfg(test)]
    pub(crate) fn daemon_build_count(&self) -> usize {
        self.daemon_builds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir_result(path: &str) -> FuzzyMatchResult {
        FuzzyMatchResult {
            path: nucleo::Utf32String::from(path),
            is_dir: true,
            ..Default::default()
        }
    }

    #[test]
    fn try_replace_commits_a_backslash_directory_on_windows() {
        let mut state = FileSearchState::new(Path::new("."));
        let src = "@src\\";
        let ctx = context::detect(src, src.len()).expect("context");
        state.set_test_state(ctx, vec![dir_result("src")], 0);
        let r = state.try_replace_for(src, true).expect("replacement");
        assert!(r.dismiss);
        assert_eq!(r.text, "src/ ");
        assert!(state.try_replace_for(src, false).is_none());
    }

    #[test]
    fn clearing_the_context_reads_an_outside_folder_again() {
        let (root, outside) = outside_fixture();
        let mut state = FileSearchState::new(root.path());
        let text = format!("@{}/", outside.path().display());
        state.update_context_with(&text, text.len(), true);
        let before = state.result_count();
        state.clear_context();
        std::fs::write(outside.path().join("later.txt"), "x").unwrap();
        state.update_context_with(&text, text.len(), true);
        assert_eq!(state.result_count(), before + 1);
    }

    /// A snapshot the daemon published before it received the latest query is refused, however high its generation.
    #[test]
    fn a_snapshot_from_before_the_latest_query_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut state = FileSearchState::new(dir.path());
        state.update_context("@alpha", 6);
        state.update_context("@alphab", 7);
        let sent = state.daemon.as_ref().expect("daemon").sent();
        let snapshot = |answered, name| FuzzyMatcherDaemonResults {
            topk: Arc::from(vec![dir_result(name)]),
            num_items: 1,
            status: Default::default(),
            generation: 1000,
            answered,
        };
        assert!(!state.apply(snapshot(sent - 1, "stale")));
        assert!(state.apply(snapshot(sent, "current")));
    }

    #[test]
    fn a_query_takes_backslashes_on_windows() {
        assert_eq!(matcher_needle("src/foo/", true), "src\\foo\\");
        assert_eq!(matcher_needle("src/foo/", false), "src/foo/");
    }

    /// Poll until the matcher has finished answering the current query.
    fn settle(state: &mut FileSearchState) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            state.poll();
            if !state.results_stale && state.results.status.done {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "no answer in time");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn a_windows_folder_drills_in_after_either_separator() {
        // The walker reports paths with the native separator. These names give the Windows form everywhere:
        // nested folders on Windows, flat names holding a `\` elsewhere
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::create_dir(dir.path().join("src\\foo")).unwrap();
        std::fs::write(dir.path().join("src\\foo\\a.rs"), "").unwrap();
        for typed in ["@src\\", "@src/"] {
            let mut state = FileSearchState::new(dir.path());
            state.update_context_for(typed, typed.len(), false, true);
            settle(&mut state);
            state.selected = state
                .results
                .topk
                .iter()
                .position(|m| m.is_dir && m.path.to_string() == "src\\foo")
                .unwrap_or_else(|| panic!("{typed}: folder not listed"));

            let r = state.try_replace_for(typed, true).expect("replacement");
            assert!(!r.dismiss);
            let mut text = typed.to_owned();
            text.replace_range(r.range.clone(), &r.text);
            state.update_context_for(&text, r.cursor, false, true);
            settle(&mut state);
            assert!(
                state
                    .results
                    .topk
                    .iter()
                    .any(|m| m.path.to_string() == "src\\foo\\a.rs"),
                "{text}: empty folder listing"
            );
        }
    }

    #[test]
    fn try_replace_commits_directory_already_present() {
        // The selected dir's `/`-append already matches the token text, so acceptance commits (dismiss) rather than drilling
        let mut state = FileSearchState::new(Path::new("."));

        // At the prompt end: append a trailing space so typing can continue.
        let src = "@src/";
        let ctx = context::detect(src, src.len()).expect("context");
        state.set_test_state(ctx, vec![dir_result("src")], 0);
        let r = state.try_replace(src).expect("replacement");
        assert!(r.dismiss);
        assert_eq!(r.range, 1..5);
        assert_eq!(r.text, "src/ ");
        assert_eq!(r.cursor, "@src/ ".len());

        // Mid-prompt: no appended space; step past the existing terminator.
        let src = "@src/ tail";
        let ctx = context::detect(src, 5).expect("context");
        state.set_test_state(ctx, vec![dir_result("src")], 0);
        let r = state.try_replace(src).expect("replacement");
        assert!(r.dismiss);
        assert_eq!(r.text, "src/");
        assert_eq!(r.cursor, 6);

        // Mid-prompt with a multibyte terminator: step past the whole char.
        let src = "@src/\u{a0}tail";
        let ctx = context::detect(src, 5).expect("context");
        state.set_test_state(ctx, vec![dir_result("src")], 0);
        let r = state.try_replace(src).expect("replacement");
        assert!(r.dismiss);
        assert_eq!(r.text, "src/");
        assert_eq!(r.cursor, 5 + '\u{a0}'.len_utf8());
    }

    /// Typing quickly changes the query faster than the matcher answers. Until it does, the list on screen belongs to the
    /// PREVIOUS query: accepting from it would insert a file the user has already typed past.
    #[test]
    fn a_match_from_an_earlier_query_is_not_accepted_after_the_query_changes() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("alpha_marker.txt"), "a").unwrap();
        std::fs::write(dir.path().join("zeta_only.txt"), "z").unwrap();
        let mut state = FileSearchState::new(dir.path());
        let wait_for = |state: &mut FileSearchState, needle: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                state.poll();
                if state
                    .selected_result()
                    .is_some_and(|r| r.path.to_string().contains(needle))
                {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "no match for {needle:?} in time"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        state.update_context("@alpha", 6);
        wait_for(&mut state, "alpha_marker");

        // The same query again (a cursor move) keeps its answer.
        state.update_context("@alpha", 6);
        assert!(state.selected_result().is_some());

        // A different query: the old list may still be drawn, but nothing in it can be accepted.
        state.update_context("@zeta", 5);
        assert!(
            state.selected_result().is_none(),
            "accepted a match for \"alpha\" while the query is \"zeta\""
        );
        assert!(!state.select_hovered());

        // Once the matcher answers the new query, its matches are acceptable.
        wait_for(&mut state, "zeta_only");
    }

    fn outside_fixture() -> (tempfile::TempDir, tempfile::TempDir) {
        let root = tempfile::tempdir().expect("workspace");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::write(outside.path().join("notes.md"), "n").unwrap();
        std::fs::write(outside.path().join(".secret"), "s").unwrap();
        std::fs::create_dir(outside.path().join("docs")).unwrap();
        std::fs::write(outside.path().join("docs").join("a.md"), "a").unwrap();
        (root, outside)
    }

    fn names(results: &[FuzzyMatchResult]) -> Vec<String> {
        results.iter().map(|r| r.path.to_string()).collect()
    }

    #[test]
    fn outside_listing_shows_the_folder_as_typed_dirs_first_and_hides_dotfiles() {
        let (root, outside) = outside_fixture();
        let q = format!("{}/", outside.path().display());
        let rows = list_outside(root.path(), None, &q, false);
        assert_eq!(names(&rows), [format!("{q}docs"), format!("{q}notes.md")]);
        assert!(rows[0].is_dir && !rows[1].is_dir);
        // `@!` and a typed leading dot both reach hidden files
        assert!(names(&list_outside(root.path(), None, &q, true)).contains(&format!("{q}.secret")));
        let dotted = format!("{q}.se");
        assert_eq!(
            names(&list_outside(root.path(), None, &dotted, false)),
            [format!("{q}.secret")]
        );
        // The name typed after the last slash filters
        let filtered = format!("{q}no");
        assert_eq!(
            names(&list_outside(root.path(), None, &filtered, false)),
            [format!("{q}notes.md")]
        );
    }

    /// Typing a name in the same folder filters the entries already read; the folder is not read again.
    #[test]
    fn outside_listing_reads_a_folder_once_while_the_name_is_typed() {
        let (root, outside) = outside_fixture();
        let q = format!("{}/", outside.path().display());
        let mut cache = None;
        assert_eq!(
            list_outside_cached(root.path(), None, &q, false, &mut cache).len(),
            2
        );
        std::fs::write(outside.path().join("new.md"), "x").unwrap();
        let typed = format!("{q}n");
        assert_eq!(
            names(&list_outside_cached(
                root.path(),
                None,
                &typed,
                false,
                &mut cache
            )),
            [format!("{q}notes.md")]
        );
        // Another folder is read fresh.
        let docs = format!("{q}docs/");
        assert_eq!(
            names(&list_outside_cached(
                root.path(),
                None,
                &docs,
                false,
                &mut cache
            )),
            [format!("{docs}a.md")]
        );
    }

    #[test]
    fn outside_listing_resolves_home_and_parent_prefixes() {
        let (root, outside) = outside_fixture();
        let rows = list_outside(root.path(), Some(outside.path()), "~/docs/", false);
        assert_eq!(names(&rows), ["~/docs/a.md"]);
        // No home directory: `~/` lists nothing rather than guessing
        assert!(list_outside(root.path(), None, "~/", false).is_empty());
        // `../` is relative to the workspace root
        let child = root.path().join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(root.path().join("sibling.txt"), "x").unwrap();
        let rows = list_outside(&child, None, "../sib", false);
        assert_eq!(names(&rows), ["../sibling.txt"]);
        assert!(list_outside(root.path(), None, "/nonexistent-fuigo-zzz/", false).is_empty());
    }

    #[test]
    fn outside_context_lists_directly_and_never_builds_the_matcher() {
        let (root, outside) = outside_fixture();
        let mut state = FileSearchState::new(root.path());
        let text = format!("@{}/", outside.path().display());
        state.update_context_with(&text, text.len(), true);
        assert!(state.context().is_some());
        assert_eq!(state.result_count(), 2);
        assert!(!state.daemon_is_built());
        assert!(!state.poll());
        // Leaving the outside path returns to the workspace matcher
        state.update_context_with("@al", 3, true);
        assert!(state.daemon_is_built());
    }

    /// Closing the picker and opening it again reads the folder again.
    #[test]
    fn reopening_the_picker_reads_an_outside_folder_again() {
        let (root, outside) = outside_fixture();
        let mut state = FileSearchState::new(root.path());
        let text = format!("@{}/", outside.path().display());
        state.update_context_with(&text, text.len(), true);
        assert_eq!(state.result_count(), 2);
        state.clear_context();
        std::fs::write(outside.path().join("later.md"), "x").unwrap();
        state.update_context_with(&text, text.len(), true);
        assert_eq!(state.result_count(), 3);
    }

    /// Browsing an outside folder must not leave the workspace picker blank when the user comes back to a bare `@`.
    #[test]
    fn bare_at_after_outside_browsing_still_lists_the_workspace() {
        let (root, outside) = outside_fixture();
        std::fs::write(root.path().join("inrepo.txt"), "r").unwrap();
        let mut state = FileSearchState::new(root.path());
        let text = format!("@{}/", outside.path().display());
        for _ in 0..8 {
            state.update_context_with(&text, text.len(), true);
        }
        state.update_context_with("@", 1, true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while state.result_count() == 0 {
            state.poll();
            assert!(
                std::time::Instant::now() < deadline,
                "bare @ stayed blank after outside browsing"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// `at_picker_outside_workspace = false`: the same path is handed to the workspace matcher, exactly as before the setting existed.
    #[test]
    fn outside_listing_off_keeps_the_workspace_only_picker() {
        let (root, outside) = outside_fixture();
        let mut state = FileSearchState::new(root.path());
        let text = format!("@{}/", outside.path().display());
        state.update_context_with(&text, text.len(), false);
        assert!(state.daemon_is_built());
        assert_eq!(state.result_count(), 0);
    }

    #[test]
    fn retarget_drops_built_daemon() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut state = FileSearchState::new(dir.path());
        state.update_context("@alpha", "@alpha".len());
        assert!(state.daemon_is_built());

        state.retarget(Path::new(".."));
        assert_eq!(state.root(), Path::new(".."));
        assert!(!state.daemon_is_built());
    }

    #[test]
    fn poll_does_not_build_daemon() {
        let mut state = FileSearchState::new(Path::new("."));
        // With no @-context, poll returns early and never touches the daemon.
        assert!(!state.poll());
        assert!(!state.daemon_is_built());

        // With an @-context but an unbuilt daemon, poll must not force construction.
        let ctx = context::detect("@foo", 4).expect("context");
        state.set_test_state(ctx, Vec::new(), 0);
        assert!(state.context().is_some());
        assert!(!state.poll());
        assert!(!state.daemon_is_built());
    }

    #[test]
    fn daemon_is_built_lazily_on_first_use() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut state = FileSearchState::new(dir.path());
        assert!(!state.daemon_is_built());

        // The first @-search interaction builds the daemon lazily.
        state.update_context("@alpha", "@alpha".len());
        assert!(state.daemon_is_built());
        assert!(state.context().is_some());

        // A query edit stays in @-mode and reuses the same daemon: the build count stays at 1, proving no drop-and-rebuild
        assert_eq!(state.daemon_build_count(), 1);
        state.update_context("@alpha_marker", "@alpha_marker".len());
        assert!(state.daemon_is_built());
        assert_eq!(state.daemon_build_count(), 1);
    }
}
