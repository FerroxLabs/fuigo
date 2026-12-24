//! Shared markdown content with cached word-wrapping.
//!
//! [`MarkdownContent`] wraps a [`StreamingMarkdownRenderer`] and caches the word-wrapped output.
//! Repeated calls to [`output()`](MarkdownContent::output) at the same width are free after the first wrap.
//! Used by both [`AgentMessageBlock`](super::AgentMessageBlock) and [`ThinkingBlock`](super::ThinkingBlock).

use std::cell::RefCell;

use ratatui::text::Line;

use crate::render::wrapping::word_wrap_lines_with_joiners;
use crate::scrollback::types::{BlockLine, BlockOutput};

use super::quote_bar::QuoteBarStrip;

pub(crate) const MARKDOWN_BODY_RANGE: u16 = 0;
use crate::syntax::get_syntect;
use crate::theme::{cache as theme_cache, md_style};
use fuigo_markdown::StreamingMarkdownRenderer;

/// Mutable rendering state behind a single `RefCell`.
///
/// Groups the renderer and wrap-cache together.
/// `ensure_wrapped` (called from `&self` methods via the `BlockContent` trait) can then update the table-width setting and the cache in one borrow.
#[derive(Debug, Clone)]
struct RenderState {
    renderer: StreamingMarkdownRenderer,
    /// Cached word-wrap result keyed on `(width, generation, theme)`.
    cache_width: usize,
    cache_generation: u64,
    cache_theme: theme_cache::RenderKey,
    cache_lines: Vec<Line<'static>>,
    cache_joiners: Vec<Option<String>>,
    /// Number of pre-wrap (renderer output) lines that were frozen at the time we last wrapped.
    /// Lines `0..frozen_pre_wrap_count` are stable and their wrapped output is cached in `cache_lines[0..frozen_wrapped_count]`.
    frozen_pre_wrap_count: usize,
    /// Number of post-wrap lines produced by the frozen prefix.
    frozen_wrapped_count: usize,
    /// `finish()` was called and its full parse has not run yet (W-TUI-82).
    /// Replay finishes every message at once; the parse runs on first use instead, so off-screen history never parses.
    finish_pending: bool,
    /// [`MarkdownContent::rendered_plain_text`] of the current lines; cleared wherever the renderer runs.
    plain_text: Option<String>,
}

impl RenderState {
    /// Run a deferred `finish()` parse before anything reads or extends the renderer.
    fn settle(&mut self) {
        if self.finish_pending {
            self.finish_pending = false;
            full_finish(&mut self.renderer);
            self.plain_text = None;
        }
    }
}

/// Upper bound on the `[Copy]` rows of an unparsed reply, read from its markdown source (W-TUI-82).
/// Each fence line counts as half a block, a table delimiter row as one table, and any indented line as one indented block.
fn source_copy_row_estimate(src: &str) -> usize {
    let (mut fences, mut tables, mut indented) = (0usize, 0usize, false);
    for line in src.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            fences += 1;
        } else if t.contains('|') && t.contains('-') && t.chars().all(|c| "|-: ".contains(c)) {
            tables += 1;
        } else if line.starts_with("    ") || line.starts_with('\t') {
            indented = true;
        }
    }
    fences.div_ceil(2) + tables + usize::from(indented)
}

#[cfg(test)]
thread_local! {
    /// Full `finish` parses run on this thread (W-TUI-82 test counter).
    static FULL_FINISH_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Full `finish` parses run on this thread so far (W-TUI-82 tests).
#[cfg(test)]
pub(crate) fn full_finish_parses() -> usize {
    FULL_FINISH_PARSES.with(|c| c.get())
}

/// The renderer's full end-of-stream parse.
fn full_finish(renderer: &mut StreamingMarkdownRenderer) {
    #[cfg(test)]
    FULL_FINISH_PARSES.with(|c| c.set(c.get() + 1));
    renderer.finish(Some(get_syntect()));
}

/// Shared markdown content with generation-tracked word-wrap cache.
///
/// Owns a [`StreamingMarkdownRenderer`] and provides:
/// - Mutation via `push_chunk`, `finish`, `set_raw_mode`
/// - Cached word-wrapping via `wrapped_lines` and `output`
///
/// Every mutation bumps an internal generation counter.
/// The wrap cache is keyed on `(width, generation)`, so scrolling (which doesn't change content) returns the cached result instantly.
#[derive(Debug, Clone)]
pub struct MarkdownContent {
    state: RefCell<RenderState>,
    current_raw: bool,
    generation: u64,
    /// The text exactly as it arrived. The renderer is fed a tab-expanded copy (a tab cannot be drawn), so copies of the
    /// source and of code blocks are taken from this one and keep their tabs.
    original: String,
}

/// The tail of `original` whose tab expansion is `expanded`, if there is one: the line as written, minus any container prefix.
fn restore_tail<'a>(original: &'a str, expanded: &str) -> Option<&'a str> {
    original
        .char_indices()
        .map(|(at, _)| at)
        .chain(std::iter::once(original.len()))
        .map(|at| &original[at..])
        .find(|tail| fuigo_pager_render::appearance::expand_tabs(tail) == expanded)
}

#[cfg(test)]
thread_local! {
    /// How many times a block's plain text was derived from its rendered lines, on this thread.
    pub(crate) static PLAIN_TEXT_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Borrowed view of cached wrapped lines and joiners.
///
/// Returned by [`MarkdownContent::wrapped_lines`] for blocks that need to post-process the wrapped output (e.g., blending, truncation).
pub struct WrappedLines<'a> {
    pub lines: &'a [Line<'static>],
    pub joiners: &'a [Option<String>],
}

impl MarkdownContent {
    /// Create with initial text (rendered immediately).
    pub fn new(text: impl Into<String>) -> Self {
        Self::new_with_table_width(text, None)
    }

    /// Create with initial text and an optional table width constraint.
    ///
    /// When `max_table_width` is `Some(w)`, tables are constrained to fit within `w` display columns.
    /// Useful for pre-rendering markdown before the final display width is known (e.g., plan preview).
    /// A single newline keeps its line break, as upstream renders replies (W-TUI-21).
    pub fn new_with_table_width(text: impl Into<String>, max_table_width: Option<usize>) -> Self {
        Self::new_inner(text, max_table_width, false)
    }

    /// Create source-faithful content: CommonMark soft breaks are preserved as line breaks instead of collapsing to spaces.
    /// Each source line then maps 1:1 to a rendered line.
    ///
    /// Used by the line-numbered plan preview, where rendered lines must map back to file lines (e.g. for commenting on a line range).
    pub fn new_source_faithful(text: impl Into<String>, max_table_width: Option<usize>) -> Self {
        Self::new_inner(text, max_table_width, false)
    }

    fn new_inner(
        text: impl Into<String>,
        max_table_width: Option<usize>,
        collapse_soft_breaks: bool,
    ) -> Self {
        let mut renderer = StreamingMarkdownRenderer::new(md_style::style(), true);
        renderer.set_max_table_width(max_table_width);
        renderer.set_collapse_soft_breaks(collapse_soft_breaks);
        let text: String = text.into();
        let expanded = fuigo_pager_render::appearance::expand_tabs(&text);
        renderer.push(&expanded);
        // finish() (not render()) so the streaming LaTeX-delimiter normalizer flushes any trailing held-back delimiter bytes
        // This is a complete, one-shot document
        full_finish(&mut renderer);
        Self {
            state: RefCell::new(RenderState {
                renderer,
                cache_width: 0,
                cache_generation: 0,
                cache_theme: theme_cache::render_key(),
                cache_lines: Vec::new(),
                cache_joiners: Vec::new(),
                frozen_pre_wrap_count: 0,
                frozen_wrapped_count: 0,
                finish_pending: false,
                plain_text: None,
            }),
            current_raw: false,
            generation: 1,
            original: text,
        }
    }

    /// Create empty for streaming.
    pub fn streaming() -> Self {
        let mut renderer = StreamingMarkdownRenderer::new(md_style::style(), true);
        // Single newlines keep their line break, like the one-shot form (W-TUI-21).
        renderer.set_collapse_soft_breaks(false);
        Self {
            state: RefCell::new(RenderState {
                renderer,
                cache_width: 0,
                cache_generation: 0,
                cache_theme: theme_cache::render_key(),
                cache_lines: Vec::new(),
                cache_joiners: Vec::new(),
                frozen_pre_wrap_count: 0,
                frozen_wrapped_count: 0,
                finish_pending: false,
                plain_text: None,
            }),
            current_raw: false,
            generation: 0,
            original: String::new(),
        }
    }

    /// Append a streaming chunk and re-render.
    pub fn push_chunk(&mut self, chunk: &str) {
        let expanded = fuigo_pager_render::appearance::expand_tabs(chunk);
        self.original.push_str(chunk);
        let state = self.state.get_mut();
        state.settle();
        state
            .renderer
            .push_and_render(&expanded, Some(get_syntect()));
        state.plain_text = None;
        self.generation += 1;
    }

    /// Append a chunk without rendering immediately.
    ///
    /// Used for historical replay during `session/load` so the pager can batch markdown work and render once after replay completes.
    pub fn push_chunk_deferred(&mut self, chunk: &str) {
        let expanded = fuigo_pager_render::appearance::expand_tabs(chunk);
        self.original.push_str(chunk);
        let state = self.state.get_mut();
        state.settle();
        state.renderer.push(&expanded);
        state.plain_text = None;
        self.generation += 1;
    }

    /// Finish streaming: full re-render for correctness.
    /// The parse is deferred to first use (W-TUI-82): replay finishes every message, and most are never drawn.
    pub fn finish(&mut self) {
        let state = self.state.get_mut();
        state.finish_pending = true;
        // finish() does a full re-render; reset frozen tracking so the next ensure_wrapped re-wraps everything from the new output
        state.frozen_pre_wrap_count = 0;
        state.frozen_wrapped_count = 0;
        self.generation += 1;
    }

    /// Borrow the render state after any deferred `finish()` parse has run.
    fn settled(&self) -> std::cell::Ref<'_, RenderState> {
        self.state.borrow_mut().settle();
        self.state.borrow()
    }

    /// Get the source markdown text, tabs included.
    pub fn text(&self) -> String {
        self.original.clone()
    }

    /// The body of every fenced code block, parallel to [`Self::with_code_blocks`], with the tabs the author wrote.
    ///
    /// Tab expansion keeps every line break, so a block's body lines are the same source lines in the original text.
    /// Each body line is matched to the tail of its original line whose expansion equals it.
    pub fn code_block_texts(&self) -> Vec<String> {
        let state = self.settled();
        let view = state.renderer.view();
        let expanded_src = state.renderer.source();
        if !self.original.contains('\t') || self.original.len() == expanded_src.len() {
            return view.code_blocks.iter().map(|b| b.body.clone()).collect();
        }
        let original_lines: Vec<&str> = self.original.split('\n').collect();
        view.code_blocks
            .iter()
            .map(|block| {
                let first_line = expanded_src
                    .get(..block.source_byte_range.start)
                    .map_or(0, |head| head.matches('\n').count());
                let mut out = String::with_capacity(block.body.len());
                let mut lines = block.body.split('\n').peekable();
                let mut i = 0usize;
                while let Some(line) = lines.next() {
                    let restored = original_lines
                        .get(first_line + i)
                        .and_then(|orig| restore_tail(orig, line));
                    out.push_str(restored.unwrap_or(line));
                    if lines.peek().is_some() {
                        out.push('\n');
                    }
                    i += 1;
                }
                out
            })
            .collect()
    }

    /// Whether the source markdown is empty (zero-alloc, unlike `text()`).
    pub fn is_empty(&self) -> bool {
        self.state.borrow().renderer.source().is_empty()
    }

    /// Get the rendered text as plain text (all ratatui styles stripped).
    ///
    /// Useful for copy-to-clipboard in pretty mode.
    /// Code block lines come out with the tabs the author wrote, not the spaces they are drawn with.
    pub fn rendered_plain_text(&self) -> String {
        // A search open over a streaming reply asks every block for this several times a second, so keep the answer
        // until the rendered lines change.
        if let Some(text) = &self.settled().plain_text {
            return text.clone();
        }
        let text = self.build_plain_text();
        self.state.borrow_mut().plain_text = Some(text.clone());
        text
    }

    fn build_plain_text(&self) -> String {
        #[cfg(test)]
        PLAIN_TEXT_BUILDS.with(|c| c.set(c.get() + 1));
        let bodies = self.code_block_texts();
        let state = self.settled();
        let view = state.renderer.view();
        let mut texts: Vec<String> = view
            .lines
            .iter()
            .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        for (block, restored) in view.code_blocks.iter().zip(&bodies) {
            if restored == &block.body {
                continue;
            }
            for (offset, (drawn, original)) in
                block.body.split('\n').zip(restored.split('\n')).enumerate()
            {
                if let Some(text) = texts.get_mut(block.output_line_range.start + offset)
                    && drawn != original
                    && let Some(head) = text.strip_suffix(drawn)
                {
                    *text = format!("{head}{original}");
                }
            }
        }
        texts.join("\n")
    }

    /// Get the line source map (rendered line index to source line number).
    ///
    /// Each entry maps a pre-wrap rendered line to the source line it came from.
    /// Used for cursor stability when toggling raw/pretty mode.
    pub fn line_source_map(&self) -> Vec<usize> {
        self.settled().renderer.view().line_source_map.to_vec()
    }

    /// Get the pre-wrap rendered lines (before word wrapping).
    ///
    /// Returns cloned lines from the markdown renderer's current output.
    /// These are styled `Line<'static>` objects at their natural width, suitable for feeding into a ListPane which handles its own wrapping.
    pub fn pre_wrap_lines(&self) -> Vec<Line<'static>> {
        self.settled().renderer.view().lines.to_vec()
    }

    /// Access the pre-wrap hyperlink targets via a closure, avoiding allocation.
    pub fn with_hyperlinks<R>(&self, f: impl FnOnce(&[fuigo_markdown::HyperlinkTarget]) -> R) -> R {
        let state = self.settled();
        f(state.renderer.view().hyperlinks)
    }

    /// Access the fenced code blocks of the current rendered output via a closure, avoiding allocation.
    pub fn with_code_blocks<R>(&self, f: impl FnOnce(&[fuigo_markdown::CodeBlockSpan]) -> R) -> R {
        let state = self.settled();
        f(state.renderer.view().code_blocks)
    }

    /// The `[Copy]` rows this content earns: one per copyable fenced code block and per exportable table, in document order.
    pub fn copy_row_specs(&self) -> Vec<(std::ops::Range<usize>, super::mermaid_content::CopyRow)> {
        let bodies = self.code_block_texts();
        let state = self.settled();
        let view = state.renderer.view();
        super::copy_rows::copy_row_specs(view.code_blocks, &bodies, view.tables)
    }

    /// How many `[Copy]` rows [`Self::copy_row_specs`] would return, without building their text.
    /// Exact: a pending finish is parsed first, so whether a row exists is never decided from an estimate (R-102).
    pub fn copy_row_count(&self) -> usize {
        if !self.may_have_copy_rows() {
            return 0;
        }
        let state = self.settled();
        let view = state.renderer.view();
        super::copy_rows::copy_row_count(view.code_blocks, view.tables)
    }

    /// [`Self::copy_row_count`] for the off-screen height estimate only: a pending finish answers from the source, so the
    /// first layout parses only measured replies (W-TUI-82). The measured output then uses the exact count.
    pub fn copy_row_estimate(&self) -> usize {
        if !self.may_have_copy_rows() {
            return 0;
        }
        if self.state.borrow().finish_pending {
            return source_copy_row_estimate(&self.original);
        }
        self.copy_row_count()
    }

    /// A copy row needs a code block (a fence, or an indented line) or a table (`|`); without one, the source answers
    /// with no parse (W-TUI-82). Inline `code` is not a fence.
    fn may_have_copy_rows(&self) -> bool {
        let src = &self.original;
        src.contains("```")
            || src.contains("~~~")
            || src.contains('|')
            || src
                .lines()
                .any(|l| l.starts_with("    ") || l.starts_with('\t'))
    }

    pub fn with_table_copy_meta<R>(
        &self,
        f: impl FnOnce(&[fuigo_markdown::TableCopyMeta]) -> R,
    ) -> R {
        let state = self.settled();
        f(state.renderer.view().tables)
    }

    /// Pre-wrap line ranges of the ` ```mermaid ` blocks in the current rendered output, reflecting the current render width.
    ///
    /// Avoids allocation (no source rebuild) so the caption path can call it every frame.
    /// The detection skeleton with the diagram source lives in [`mermaid_content`](Self::mermaid_content).
    pub fn mermaid_block_ranges(&self) -> Vec<std::ops::Range<usize>> {
        let state = self.settled();
        super::mermaid_content::mermaid_block_ranges(&state.renderer.view())
    }

    /// Build the Mermaid detection skeleton from the current rendered output.
    ///
    /// Call at construction/finish (never per streaming chunk) to capture the detected diagrams.
    /// Detection only; rendering is lazy, driven by the affordance row on click.
    pub fn mermaid_content(&self) -> super::mermaid_content::MermaidContent {
        let state = self.settled();
        super::mermaid_content::MermaidContent::from_view(&state.renderer.view())
    }

    /// Get the current generation counter.
    ///
    /// Bumped on every content mutation (push_chunk, finish, set_raw_mode).
    /// Used by viewers to detect when items need rebuilding.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether the content is currently in raw mode.
    pub fn is_raw(&self) -> bool {
        self.current_raw
    }

    /// Drop the word-wrap cache (`cache_lines` / `cache_joiners`).
    ///
    /// The next `output()` / `wrapped_lines()` call rebuilds it from the renderer's pre-wrap output.
    /// That is the exact path a width or theme change already takes.
    /// Used by off-screen cache eviction.
    /// For a long session the post-wrap copy of every styled line is one of the largest per-block allocations.
    /// Only entries near the viewport need it hot.
    pub fn evict_wrap_cache(&self) {
        let mut state = self.state.borrow_mut();
        if state.cache_lines.is_empty() && state.cache_joiners.is_empty() {
            return;
        }
        state.cache_lines = Vec::new();
        state.cache_joiners = Vec::new();
        state.cache_generation = u64::MAX; // force rebuild on next use
        state.frozen_pre_wrap_count = 0;
        state.frozen_wrapped_count = 0;
    }

    /// Toggle raw mode, re-rendering if changed.
    pub fn set_raw_mode(&mut self, raw: bool) {
        if self.current_raw != raw {
            self.current_raw = raw;
            let state = self.state.get_mut();
            state.settle();
            state.renderer.set_pretty(!raw);
            state.renderer.render(Some(get_syntect()));
            state.plain_text = None;
            // set_pretty resets renderer frozen state
            state.frozen_pre_wrap_count = 0;
            state.frozen_wrapped_count = 0;
            self.generation += 1;
        }
    }

    /// Ensure the wrap cache is populated for the given width.
    ///
    /// Uses incremental wrapping: only re-wraps lines after the renderer's frozen boundary.
    /// Frozen (stable) lines are wrapped once and cached.
    /// This turns streaming from O(N^2) total wrapping to ~O(N).
    fn ensure_wrapped(&self, width: usize) {
        let mut state = self.state.borrow_mut();
        state.settle();
        let current_theme = theme_cache::render_key();

        // If the theme changed, update the renderer's style so the re-render below picks up the new colors
        // Resetting cache_generation forces the cache to rebuild even if width and content haven't changed
        if state.cache_theme != current_theme {
            state.renderer.set_style(md_style::style());
            state.cache_theme = current_theme;
            state.cache_generation = u64::MAX; // force cache miss
            // set_style resets renderer frozen state, so our tracking is stale
            state.frozen_pre_wrap_count = 0;
            state.frozen_wrapped_count = 0;
        }

        if state.cache_width == width && state.cache_generation == self.generation {
            return;
        }

        // Width or theme changed: full re-wrap (frozen cache invalid)
        let width_changed = state.cache_width != width;
        if width_changed {
            state.frozen_pre_wrap_count = 0;
            state.frozen_wrapped_count = 0;
        }

        // Update table width and re-render (only re-renders tail internally).
        state.renderer.set_max_table_width(Some(width));
        state.renderer.render(Some(get_syntect()));
        state.plain_text = None;

        let frozen_count = state.renderer.frozen_lines_count();

        // --- Incremental wrapping ---
        //
        // The renderer guarantees that view().lines[0..frozen_count] are stable.
        // Only two ranges need wrapping:
        // 1. Newly frozen lines (frozen_pre_wrap_count..frozen_count)
        // 2. Tail lines (frozen_count..total_lines)
        //
        // The cached frozen wrapped output (cache_lines[0..frozen_wrapped_count]) is preserved as-is
        //
        // We clone the line slices we need *before* mutating cache_lines, because view() borrows the renderer immutably

        // Step 1: Wrap any newly frozen lines
        let new_frozen_wrapped = if frozen_count > state.frozen_pre_wrap_count {
            let new_frozen: Vec<Line<'static>> =
                state.renderer.view().lines[state.frozen_pre_wrap_count..frozen_count].to_vec();
            Some(word_wrap_lines_with_joiners(new_frozen, width))
        } else {
            None
        };

        // Step 2: Wrap the tail (unfrozen) lines
        let total_lines = state.renderer.view().lines.len();
        let tail_wrapped = if frozen_count < total_lines {
            let tail: Vec<Line<'static>> = state.renderer.view().lines[frozen_count..].to_vec();
            Some(word_wrap_lines_with_joiners(tail, width))
        } else {
            None
        };

        // Now mutate the cache (no more borrows of view/renderer)
        // Truncate the stale tail, keeping only the previously frozen wrapped output
        let frozen_wc = state.frozen_wrapped_count;
        state.cache_lines.truncate(frozen_wc);
        state.cache_joiners.truncate(frozen_wc);

        // Append newly frozen wrapped lines
        if let Some((new_lines, new_joiners)) = new_frozen_wrapped {
            state.cache_lines.extend(new_lines);
            state.cache_joiners.extend(new_joiners);
            state.frozen_pre_wrap_count = frozen_count;
            state.frozen_wrapped_count = state.cache_lines.len();
        }

        // Append tail wrapped lines
        if let Some((tail_lines, tail_joiners)) = tail_wrapped {
            state.cache_lines.extend(tail_lines);
            state.cache_joiners.extend(tail_joiners);
        }

        state.cache_width = width;
        state.cache_generation = self.generation;
    }

    /// Access cached wrapped lines + joiners for post-processing.
    ///
    /// The closure receives a [`WrappedLines`] reference valid for the duration of the call.
    /// That avoids cloning when the caller only needs to inspect or slice the lines (e.g., ThinkingBlock truncation).
    pub fn with_wrapped_lines<R>(&self, width: usize, f: impl FnOnce(WrappedLines<'_>) -> R) -> R {
        self.ensure_wrapped(width);
        let state = self.state.borrow();
        f(WrappedLines {
            lines: &state.cache_lines,
            joiners: &state.cache_joiners,
        })
    }

    /// Build a [`BlockOutput`] from the cached wrapped lines.
    ///
    /// Each line is converted to a [`BlockLine`] with joiner and optional background color (from the line's style, e.g., for code blocks).
    /// This is the common path used by [`AgentMessageBlock`](super::AgentMessageBlock).
    pub fn output(&self, width: usize) -> BlockOutput {
        // Raw mode shows the source `>` markers verbatim; nothing to exclude
        let strip = QuoteBarStrip::new(!self.current_raw);
        self.with_wrapped_lines(width, |wrapped| {
            if wrapped.lines.is_empty() {
                BlockOutput {
                    lines: vec![Line::from("").into()],
                }
            } else {
                BlockOutput {
                    lines: wrapped
                        .lines
                        .iter()
                        .zip(wrapped.joiners.iter())
                        .map(|(line, joiner)| {
                            let mut content = line.clone();
                            let selectable = strip.selectable(&mut content);
                            // For list/blockquote lines, even the first wrapped line includes the
                            // "│ " prefix. Measure indent_width from the actual line content to
                            // correctly exclude it from logical width calculations.
                            let indent_width = compute_subsequent_indent_width(line);
                            let mut block_line = BlockLine::styled(content)
                                .with_selection_range(Some(MARKDOWN_BODY_RANGE))
                                .with_joiner(joiner.clone());
                            block_line.indent_width = indent_width;
                            block_line.selectable = selectable;
                            if let Some(bg) = line.style.bg {
                                block_line.with_background(bg)
                            } else {
                                block_line
                            }
                        })
                        .collect(),
                }
            }
        })
    }
}

/// Compute the display width of the `subsequent_indent` prefix on a wrapped continuation line. This width is NOT
/// part of the logical pre-wrap content, so hyperlink column mapping must exclude it. Returns 0 for lines without
/// recognizable indent prefixes.
pub(super) fn compute_subsequent_indent_width(line: &Line<'_>) -> usize {
    use unicode_width::UnicodeWidthStr;

    // Flatten the line's spans into plain text
    let flat: String = line.spans.iter().map(|s| s.content.as_ref()).collect();

    // Blockquote/list lines start with one or more "│ " (U+2502 + space) prefixes
    let mut width = 0;
    let mut chars = flat.chars();
    while let Some('\u{2502}') = chars.next() {
        if chars.next() == Some(' ') {
            width += UnicodeWidthStr::width("\u{2502} ");
        } else {
            break;
        }
    }
    width
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scrollback::types::Selectable;

    fn md_fingerprint(md: &MarkdownContent) -> String {
        md.output(80)
            .lines
            .iter()
            .map(|l| format!("{:?}", l.content))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Same defect as the entry cache: `current_kind()` is a nominal `FuigoNight` under the terminal-native lock, so a wrap cache keyed on it
    /// kept the pre-switch colours across a live `/minimal` and `/fullscreen` switch.
    #[test]
    fn wrap_cache_misses_when_the_terminal_native_lock_toggles() {
        struct Unlock;
        impl Drop for Unlock {
            fn drop(&mut self) {
                theme_cache::set_terminal_native_lock(false);
            }
        }
        let _theme = theme_cache::pin_theme();
        theme_cache::set_terminal_native_lock(false);
        let _unlock = Unlock;
        let text = "# Heading\n\nsome **bold** text and `code`\n";

        let live = MarkdownContent::new(text);
        let full_before = md_fingerprint(&live);

        theme_cache::set_terminal_native_lock(true);
        let fresh_locked = md_fingerprint(&MarkdownContent::new(text));
        assert_ne!(
            full_before, fresh_locked,
            "premise: the locked palette must paint markdown differently, or this test proves nothing"
        );
        assert_eq!(
            md_fingerprint(&live),
            fresh_locked,
            "a block rendered before the lock must repaint under it"
        );
        theme_cache::set_terminal_native_lock(false);
        assert_eq!(md_fingerprint(&live), full_before);
    }

    #[test]
    fn plain_text_follows_every_change_to_the_rendered_lines() {
        let source = "Intro\n\n| name | value |\n|---|---|\n| alpha | a rather long cell that has to wrap |\n\n```rust\n\tfn a() {}\n```\n";
        let fresh = |md: &MarkdownContent| {
            let memo = md.rendered_plain_text();
            let mut copy = MarkdownContent::new(md.text());
            copy.set_raw_mode(md.is_raw());
            let width = md.state.borrow().cache_width;
            if width != 0 {
                copy.with_wrapped_lines(width, |_| ());
            }
            assert_eq!(memo, copy.rendered_plain_text(), "width {width}");
        };
        let mut md = MarkdownContent::streaming();
        for chunk in source.split_inclusive('\n') {
            md.push_chunk(chunk);
            md.rendered_plain_text();
        }
        md.finish();
        fresh(&md);
        for width in [80, 24, 80] {
            md.output(width);
            fresh(&md);
        }
        md.set_raw_mode(true);
        fresh(&md);
        md.set_raw_mode(false);
        md.push_chunk_deferred("\nTail");
        md.finish();
        assert!(md.rendered_plain_text().contains("Tail"));
    }

    #[test]
    fn cache_hit_on_same_width() {
        let md = MarkdownContent::new("Hello world, this is a test line");
        let out1 = md.output(80);
        let out2 = md.output(80);
        assert_eq!(out1.lines.len(), out2.lines.len());
        // Verify cache was actually used (generation matches).
        let state = md.state.borrow();
        assert_eq!(state.cache_generation, 1);
        assert_eq!(state.cache_width, 80);
    }

    #[test]
    fn cache_invalidated_on_width_change() {
        let md = MarkdownContent::new("short");
        let out_wide = md.output(80);
        let out_narrow = md.output(5);
        // Different widths may produce different line counts.
        // At minimum, verify we didn't panic and cache updated.
        let state = md.state.borrow();
        assert_eq!(state.cache_width, 5);
        assert!(!out_wide.lines.is_empty());
        assert!(!out_narrow.lines.is_empty());
    }

    #[test]
    fn cache_invalidated_on_push_chunk() {
        let mut md = MarkdownContent::streaming();
        md.push_chunk("Hello");
        let out1 = md.output(80);
        md.push_chunk(" world");
        let out2 = md.output(80);
        // Content changed, so the output differs
        let text1: String = out1.lines.iter().map(|l| l.content.to_string()).collect();
        let text2: String = out2.lines.iter().map(|l| l.content.to_string()).collect();
        assert_ne!(text1, text2);
    }

    /// W-TUI-82: replaying 200 messages (deferred chunks, then `finish`) runs no full parse until a message is first wrapped.
    #[test]
    fn w_tui_82_replay_finish_defers_full_parse_until_first_wrap() {
        let parses = full_finish_parses;
        let before = parses();
        let mut replayed: Vec<MarkdownContent> = (0..200)
            .map(|i| {
                let mut md = MarkdownContent::streaming();
                md.push_chunk_deferred(&format!("message **{i}**\n\nsecond paragraph"));
                md
            })
            .collect();
        for md in &mut replayed {
            md.finish();
        }
        assert_eq!(parses() - before, 0, "finish alone parses nothing");

        replayed[199].with_wrapped_lines(80, |wrapped| {
            let text: Vec<String> = wrapped
                .lines
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();
            assert_eq!(text, vec!["message 199", "", "second paragraph"]);
        });
        assert_eq!(
            parses() - before,
            1,
            "the first wrap runs exactly one parse"
        );
        replayed[199].with_wrapped_lines(80, |_| ());
        assert_eq!(parses() - before, 1, "and only once");
    }

    /// W-TUI-21: a single newline in a reply keeps its line break (upstream), for both the one-shot and the streamed form.
    #[test]
    fn w_tui_21_reply_keeps_single_newlines() {
        let md = MarkdownContent::new("Line one\nLine two\nLine three");
        md.with_wrapped_lines(80, |wrapped| assert_eq!(wrapped.lines.len(), 3));

        let mut streamed = MarkdownContent::streaming();
        streamed.push_chunk("Line one\nLine ");
        streamed.push_chunk("two\nLine three");
        streamed.finish();
        streamed.with_wrapped_lines(80, |wrapped| assert_eq!(wrapped.lines.len(), 3));
    }

    #[test]
    fn with_wrapped_lines_provides_access() {
        // Use CommonMark hard breaks (two trailing spaces + \n) so the three logical lines render as three visual lines
        // Bare `\n` between text lines is a soft break and collapses to a space
        let md = MarkdownContent::new("Line one  \nLine two  \nLine three");
        md.with_wrapped_lines(80, |wrapped| {
            assert_eq!(wrapped.lines.len(), 3);
            assert_eq!(wrapped.joiners.len(), 3);
        });
    }

    /// End-to-end regression for the table "ghost cell" bug.
    /// A table with emoji-presentation glyphs (`⚠\u{FE0F}`, `✅`, `✗`) and an em-dash must render every row at exactly the content width.
    #[test]
    fn table_rows_fill_content_width_with_emoji() {
        use unicode_width::UnicodeWidthStr;

        let md = "| Status | Note |\n|---|---|\n| \u{26A0}\u{FE0F} warn | em \u{2014} dash |\n| \u{2705} ok | \u{2717} no |\n";
        let width = 48;
        let md_content = MarkdownContent::new(md);
        let out = md_content.output(width);

        assert!(out.lines.len() >= 6, "table should produce border + rows");
        for (i, line) in out.lines.iter().enumerate() {
            let text: String = line
                .content
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert_eq!(
                text.width(),
                width,
                "table line {i} must fill the content width, got {:?}",
                text
            );
        }
    }

    /// In-cell reflow regression: a six-column table of unbreakable tokens at width 30 must keep its right border on every line.
    /// A table that overflows the budget gets hard-clipped by the wrap layer, which eats the right `│`.
    #[test]
    fn test_six_col_table_output_30_keeps_right_border() {
        use unicode_width::UnicodeWidthStr;

        let md = "| Alpha | Bravo | Ident | DeptName | RoleName | Amount |\n\
                  |---|---|---|---|---|---|\n\
                  | LongalphaToken | TokenTwo | ID-AA1001 | EngineeringOps | ManagerRole | $145,000 |\n";
        let width = 30;
        let out = MarkdownContent::new(md).output(width);

        assert!(out.lines.len() >= 5, "table should produce borders + rows");
        for (i, line) in out.lines.iter().enumerate() {
            let text: String = line
                .content
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert_eq!(
                text.width(),
                width,
                "table line {i} must fill the content width, got {text:?}"
            );
            let right_edge = text.trim_end().chars().last();
            assert!(
                matches!(right_edge, Some('│' | '┐' | '┘' | '┤')),
                "table line {i} lost its right border: {text:?}"
            );
        }
    }

    #[test]
    fn empty_content_returns_placeholder() {
        let md = MarkdownContent::streaming();
        let out = md.output(80);
        assert_eq!(out.lines.len(), 1);
    }

    #[test]
    fn raw_mode_invalidates_cache() {
        let mut md = MarkdownContent::new("**bold** text");
        let _out1 = md.output(80);
        let gen_before = md.generation;
        md.set_raw_mode(true);
        assert_eq!(md.generation, gen_before + 1);
        md.set_raw_mode(true);
        assert_eq!(md.generation, gen_before + 1);
    }

    #[test]
    fn markdown_body_lines_share_one_selection_range() {
        let md = MarkdownContent::new("hello world this should wrap across lines");
        let out = md.output(10);
        assert!(out.lines.len() > 1);
        assert!(
            out.lines
                .iter()
                .all(|line| line.selection_range == Some(MARKDOWN_BODY_RANGE))
        );
    }

    #[test]
    fn markdown_output_keeps_joiners_for_wrapped_lines() {
        let md = MarkdownContent::new("hello world this should wrap across lines");
        let out = md.output(10);
        assert!(out.lines.len() > 1);
        assert_eq!(out.lines[0].joiner, None);
        assert!(out.lines.iter().skip(1).any(|line| line.joiner.is_some()));
    }

    #[test]
    fn markdown_body_lines_remain_selectable() {
        let md = MarkdownContent::new("hello");
        let out = md.output(80);
        assert!(matches!(out.lines[0].selectable, Selectable::All));
    }

    /// Verify that incremental wrapping during streaming produces the same output as creating a fresh MarkdownContent with the full text.
    #[test]
    fn incremental_wrap_matches_full_wrap() {
        let width = 40;

        // Build content incrementally (simulating streaming)
        let mut streaming = MarkdownContent::streaming();
        let chunks = [
            "Hello world, this is a fairly long line that should definitely wrap.\n\n",
            "Second paragraph with more text to wrap around the edges.\n\n",
            "- bullet one\n",
            "- bullet two with extra words to cause wrapping\n",
            "- bullet three\n",
        ];
        for chunk in &chunks {
            streaming.push_chunk(chunk);
            // Call output() between chunks to exercise incremental path
            let _ = streaming.output(width);
        }
        let incremental_output = streaming.output(width);

        // Build the same content in one shot
        let full_text: String = chunks.iter().copied().collect();
        let full = MarkdownContent::new(&full_text);
        let full_output = full.output(width);

        // Compare line-by-line text content
        let incremental_text: Vec<String> = incremental_output
            .lines
            .iter()
            .map(|l| l.content.to_string())
            .collect();
        let full_text_lines: Vec<String> = full_output
            .lines
            .iter()
            .map(|l| l.content.to_string())
            .collect();

        assert_eq!(
            incremental_text.len(),
            full_text_lines.len(),
            "Line count mismatch: incremental={}, full={}",
            incremental_text.len(),
            full_text_lines.len(),
        );
        for (i, (inc, full)) in incremental_text
            .iter()
            .zip(full_text_lines.iter())
            .enumerate()
        {
            assert_eq!(inc, full, "Line {i} mismatch");
        }
    }

    /// Verify that the frozen wrap cache is actually being used (not just re-wrapping everything each time).
    #[test]
    fn frozen_cache_is_reused() {
        let width = 40;
        let mut md = MarkdownContent::streaming();

        // Push enough content to establish frozen lines
        md.push_chunk("First paragraph of text.\n\nSecond paragraph.\n\n");
        let _ = md.output(width);

        let state = md.state.borrow();
        let frozen_count_after_first = state.frozen_wrapped_count;
        drop(state);

        // Push more content
        md.push_chunk("Third paragraph.\n\n");
        let _ = md.output(width);

        let state = md.state.borrow();
        assert!(
            state.frozen_wrapped_count >= frozen_count_after_first,
            "Frozen count should grow monotonically: before={}, after={}",
            frozen_count_after_first,
            state.frozen_wrapped_count,
        );
    }
}
