//! SearchReplace tool implementation.
//!
//! This tool performs exact string replacements in files with support for:
//! - Exact string replacement (find/replace)
//! - New file creation (when `old_string` is empty)
//! - Replace all mode (`replace_all: true`)
//! - Read-before-edit validation (non-concise mode)
//! - External modification detection

use crate::types::output::SearchReplaceEditDetail;

// ============================================================================
// Shared string-edit helpers
// ============================================================================

/// Render a snippet of the file with line numbers around the edit.
pub(crate) fn render_snippet(
    new_text: &str,
    new_string: &str,
    start_pos: usize,
    context_size: usize,
) -> (String, String, String) {
    let LineRange {
        start_line,
        end_line,
    } = compute_line_range(new_text, start_pos, new_string);
    let total_lines_count = new_text.split_inclusive('\n').count();
    let lines = new_text.split_inclusive('\n').collect::<Vec<_>>();

    let snippet_start = start_line.saturating_sub(context_size);
    let snippet_end = (end_line + context_size).min(total_lines_count.saturating_sub(1));

    let before_context = if snippet_start < start_line {
        lines[snippet_start..start_line].join("")
    } else {
        String::new()
    };

    let after_context = if end_line < snippet_end {
        lines[(end_line + 1)..=snippet_end].join("")
    } else {
        String::new()
    };

    let snippet = lines
        .iter()
        .enumerate()
        .map(|(line_num, line)| format!("{}→{}", line_num + 1, line))
        .skip(snippet_start)
        .take(snippet_end - snippet_start + 1)
        .collect::<String>();

    (snippet, before_context, after_context)
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
/// 0-based inclusive start and end line indices
pub(crate) struct LineRange {
    pub start_line: usize,
    pub end_line: usize,
}

/// Compute the line range of the inserted text in the text
pub(crate) fn compute_line_range(text: &str, start_pos: usize, inserted_text: &str) -> LineRange {
    let start_line = text[..start_pos].matches('\n').count();
    let lines_in_inserted = inserted_text.split_inclusive('\n').count().max(1);
    let end_line = start_line + lines_in_inserted - 1;
    LineRange {
        start_line,
        end_line,
    }
}

/// Replace text at specific positions and return new text with new positions.
pub(crate) fn replace_using_positions(
    text: &str,
    match_positions: &[usize],
    old_string: &str,
    new_string: &str,
) -> (String, Vec<usize>) {
    let mut new_text = String::new();
    let mut new_positions: Vec<usize> = Vec::with_capacity(match_positions.len());
    let mut last_end: usize = 0;

    for &pos in match_positions {
        new_text.push_str(&text[last_end..pos]);
        new_positions.push(new_text.len());
        new_text.push_str(new_string);
        last_end = pos + old_string.len();
    }

    new_text.push_str(&text[last_end..]);
    (new_text, new_positions)
}

/// Most text, summed over the fields of all details of one edit, that the details carry. Clients get each byte twice
/// (raw output and diff `_meta`). Ordinary edits are a few KiB; only very long lines or very many matches reach this.
pub(crate) const MAX_EDIT_DETAIL_BYTES: usize = 256 * 1024;

/// Build the edit details for the replacements, in whole lines: a copied patch must describe exactly the edit made.
///
/// `old` and `new` are each `(matched, raw)`: the text the positions index into, and the same lines with the file's own
/// line endings (the same string where nothing was normalised). `old_lens` are the lengths of the replaced spans and
/// `new_len` that of each replacement. Replacements whose context would overlap share one detail, so no detail shows
/// another's change as unchanged text. Above [`MAX_EDIT_DETAIL_BYTES`] there are no details at all.
pub(crate) fn build_edit_details(
    (old_text, old_raw): (&str, &str),
    (new_text, new_raw): (&str, &str),
    new_positions: &[usize],
    old_lens: &[usize],
    new_len: usize,
    context_lines: usize,
) -> Vec<SearchReplaceEditDetail> {
    let old_lines: Vec<&str> = old_raw.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new_raw.split_inclusive('\n').collect();
    let line_of = |text: &str, pos: usize| text[..pos].matches('\n').count();
    let at_line_end = |text: &str, pos: usize| pos == 0 || text[..pos].ends_with('\n');

    // Half-open line ranges: (old start, old end, new start, new end).
    let mut blocks: Vec<(usize, usize, usize, usize)> = Vec::new();
    let (mut added, mut removed) = (0, 0);
    for (&new_pos, &old_len) in new_positions.iter().zip(old_lens) {
        let old_pos = new_pos + removed - added;
        let (old_end, new_end) = (old_pos + old_len, new_pos + new_len);
        (added, removed) = (added + new_len, removed + old_len);
        // Unless both sides already stop at a line end, the rest of the last touched line belongs to the change.
        let tail = usize::from(!(at_line_end(old_text, old_end) && at_line_end(new_text, new_end)));
        let block = (
            line_of(old_text, old_pos),
            (line_of(old_text, old_end) + tail).min(old_lines.len()),
            line_of(new_text, new_pos),
            (line_of(new_text, new_end) + tail).min(new_lines.len()),
        );
        match blocks.last_mut() {
            Some(last) if block.0 <= last.1 + 2 * context_lines => {
                last.1 = last.1.max(block.1);
                last.3 = last.3.max(block.3);
            }
            _ => blocks.push(block),
        }
    }

    // All or nothing: a patch of only some blocks would not be the edit. Without details the pager shows the diff
    // block's strings and offers no patch. Summed from slices, before anything is copied.
    let len = |lines: &[&str]| lines.iter().map(|line| line.len()).sum::<usize>();
    let bytes: usize = blocks
        .iter()
        .map(|&(old_from, old_to, new_from, new_to)| {
            let shown_from = new_from.saturating_sub(context_lines);
            let shown_to = (new_to + context_lines).min(new_lines.len());
            len(&old_lines[old_from..old_to]) + len(&new_lines[shown_from..shown_to])
        })
        .sum();
    if bytes > MAX_EDIT_DETAIL_BYTES {
        return Vec::new();
    }

    blocks
        .into_iter()
        .map(|(old_from, old_to, new_from, new_to)| {
            // The shown lines reach the end of the file when the context after them does.
            let reaches_end = old_to + context_lines >= old_lines.len();
            SearchReplaceEditDetail {
                old_string: old_lines[old_from..old_to].concat(),
                old_line: old_from + 1,
                new_string: new_lines[new_from..new_to].concat(),
                new_line: new_from + 1,
                context_before: new_lines[new_from.saturating_sub(context_lines)..new_from]
                    .concat(),
                context_after: new_lines[new_to..(new_to + context_lines).min(new_lines.len())]
                    .concat(),
                line_prefix: String::new(),
                old_ends_without_newline: reaches_end
                    && SearchReplaceEditDetail::ends_without_newline(old_raw),
                new_ends_without_newline: reaches_end
                    && SearchReplaceEditDetail::ends_without_newline(new_raw),
            }
        })
        .collect()
}

// ============================================================================
// Normalized (confusable-aware) matching helpers
// ============================================================================

/// A single match found via confusable-normalized comparison, expressed in
/// the original text's byte coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NormalizedMatch {
    /// Byte offset in the original text where the match starts.
    pub original_start: usize,
    /// Length in bytes of the matched region in the original text.
    /// May differ from the search pattern's byte length because confusable
    /// characters have different UTF-8 widths than their ASCII equivalents.
    pub original_len: usize,
}

/// Result of normalized match search — distinguishes "no match exists" from
/// "matches exist but are unsafe to apply."
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NormalizedMatchResult {
    /// No normalized match exists in the text.
    NoMatch,
    /// One or more valid, non-overlapping matches were found.
    Matches(Vec<NormalizedMatch>),
    /// Normalized matching found candidates but they are ambiguous or unsafe
    /// (overlapping remapped spans, or partial-expansion matches that don't
    /// roundtrip correctly).  The caller should treat this as an explicit
    /// ambiguity error, NOT as "string not found."
    Ambiguous,
}

/// Find match positions using confusable-normalized comparison and remap
/// them back to the original text's byte coordinates.
///
/// Algorithm:
/// 1. Build `(normalized_text, offset_map)` via [`build_offset_map`].
/// 2. Normalize the search pattern the same way.
/// 3. Find all non-overlapping matches in `normalized_text`.
/// 4. Remap each normalized `[start..end]` span back to original bytes
///    via `offset_map`.
/// 5. **Roundtrip validation:** For each candidate, verify that
///    `normalize_confusables(&text[orig_start..orig_end]) == norm_pattern`.
///    This rejects partial-expansion matches (e.g., pattern `-` matching
///    inside em-dash `—` which normalizes to `--`).
/// 6. Reject overlapping validated spans (fail closed → `Ambiguous`).
///
/// Returns [`NormalizedMatchResult`] to distinguish no-match from ambiguity.
pub(crate) fn find_normalized_match_positions(text: &str, pattern: &str) -> NormalizedMatchResult {
    use crate::util::unicode_confusables::{build_offset_map, normalize_confusables};

    let (norm_text, offset_map) = build_offset_map(text);
    let norm_pattern = normalize_confusables(pattern);

    if norm_pattern.is_empty() {
        return NormalizedMatchResult::NoMatch;
    }

    // Collect all non-overlapping matches in normalized space and validate
    // each candidate via roundtrip check.
    let mut validated = Vec::new();
    let mut had_rejected_candidates = false;

    for (norm_start, _) in norm_text.match_indices(&norm_pattern) {
        let norm_end = norm_start + norm_pattern.len();
        let orig_start = offset_map[norm_start];
        let orig_end = offset_map[norm_end];

        // Reject zero-length or inverted spans.
        if orig_end <= orig_start {
            had_rejected_candidates = true;
            continue;
        }

        let orig_slice = &text[orig_start..orig_end];

        // Roundtrip validation: the normalized original slice must exactly
        // equal the normalized pattern.  This catches partial-expansion
        // matches (e.g., pattern "-" matching inside "—" → "--").
        if normalize_confusables(orig_slice) != norm_pattern {
            had_rejected_candidates = true;
            continue;
        }

        validated.push(NormalizedMatch {
            original_start: orig_start,
            original_len: orig_end - orig_start,
        });
    }

    if validated.is_empty() {
        // If we had candidates but all were rejected, that's ambiguity.
        // If we had zero candidates at all, that's a genuine no-match.
        return if had_rejected_candidates {
            NormalizedMatchResult::Ambiguous
        } else {
            NormalizedMatchResult::NoMatch
        };
    }

    // Reject overlapping remapped spans (fail closed on ambiguity).
    for window in validated.windows(2) {
        let end_of_prev = window[0].original_start + window[0].original_len;
        if end_of_prev > window[1].original_start {
            return NormalizedMatchResult::Ambiguous;
        }
    }

    NormalizedMatchResult::Matches(validated)
}

/// Replace text at normalized-match positions and return the new text with
/// new byte offsets of each replacement.
///
/// Each `NormalizedMatch` specifies a region in the original text (which may
/// contain Unicode confusables) to be replaced with `new_string`.
pub(crate) fn replace_normalized_matches(
    text: &str,
    matches: &[NormalizedMatch],
    new_string: &str,
) -> (String, Vec<usize>) {
    let mut result = String::new();
    let mut new_positions: Vec<usize> = Vec::with_capacity(matches.len());
    let mut last_end: usize = 0;

    for m in matches {
        result.push_str(&text[last_end..m.original_start]);
        new_positions.push(result.len());
        result.push_str(new_string);
        last_end = m.original_start + m.original_len;
    }

    result.push_str(&text[last_end..]);
    (result, new_positions)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clients read `[]` as "too large", so the limit is exact: details of [`MAX_EDIT_DETAIL_BYTES`] are sent, one byte
    /// more sends none.
    #[test]
    fn details_are_sent_up_to_the_limit_and_not_one_byte_above() {
        let old = "a".repeat(MAX_EDIT_DETAIL_BYTES / 2);
        for (extra, want) in [(0, 1), (1, 0)] {
            let new = "b".repeat(MAX_EDIT_DETAIL_BYTES / 2 + extra);
            let details =
                build_edit_details((&old, &old), (&new, &new), &[0], &[old.len()], new.len(), 3);
            assert_eq!(details.len(), want, "{extra} over the limit");
        }
    }

    #[test]
    fn render_snippet_middle_of_file_contexts() {
        let new_text = "one\ntwo NEW here\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\n";
        let inserted = "NEW here";
        let start_pos = new_text.find(inserted).unwrap();

        let (snippet, before_context, after_context) =
            render_snippet(new_text, inserted, start_pos, 3);

        let expected_snippet = "1→one\n2→two NEW here\n3→three\n4→four\n5→five\n";
        assert_eq!(snippet, expected_snippet);
        assert_eq!(before_context, "one\n");
        assert_eq!(after_context, "three\nfour\nfive\n");

        let line_range = compute_line_range(new_text, start_pos, inserted);
        assert_eq!(
            line_range,
            LineRange {
                start_line: 1,
                end_line: 1
            }
        );
    }

    #[test]
    fn render_snippet_start_of_file_contexts() {
        let new_text = "AA1\nAA2\nb\nc\nd\ne\nf\n";
        let inserted = "AA1\nAA2\n";
        let start_pos = 0;

        let (snippet, before_context, after_context) =
            render_snippet(new_text, inserted, start_pos, 3);

        let expected_snippet = "1→AA1\n2→AA2\n3→b\n4→c\n5→d\n";
        assert_eq!(snippet, expected_snippet);
        assert_eq!(before_context, "");
        assert_eq!(after_context, "b\nc\nd\n");

        let line_range = compute_line_range(new_text, start_pos, inserted);
        assert_eq!(
            line_range,
            LineRange {
                start_line: 0,
                end_line: 1
            }
        );
    }

    #[test]
    fn render_snippet_end_of_file_contexts() {
        let new_text = "a\nb\nc\nd\ne\nNEW\n";
        let inserted = "NEW\n";
        let start_pos = new_text.find(inserted).unwrap();

        let (snippet, before_context, after_context) =
            render_snippet(new_text, inserted, start_pos, 3);

        let expected_snippet = "3→c\n4→d\n5→e\n6→NEW\n";
        assert_eq!(snippet, expected_snippet);
        assert_eq!(before_context, "c\nd\ne\n");
        assert_eq!(after_context, "");

        let line_range = compute_line_range(new_text, start_pos, inserted);
        assert_eq!(
            line_range,
            LineRange {
                start_line: 5,
                end_line: 5
            }
        );
    }

    #[test]
    fn render_snippet_multiline_insertion_middle() {
        let new_text = "1\n2\nAAA\nBBB\nCCC\n3\n4\n5\n6\n7\n";
        let inserted = "AAA\nBBB\nCCC\n";
        let start_pos = new_text.find(inserted).unwrap();

        let (snippet, before_context, after_context) =
            render_snippet(new_text, inserted, start_pos, 3);

        let expected_snippet = "1→1\n2→2\n3→AAA\n4→BBB\n5→CCC\n6→3\n7→4\n8→5\n";
        assert_eq!(snippet, expected_snippet);
        assert_eq!(before_context, "1\n2\n");
        assert_eq!(after_context, "3\n4\n5\n");

        let line_range = compute_line_range(new_text, start_pos, inserted);
        assert_eq!(
            line_range,
            LineRange {
                start_line: 2,
                end_line: 4
            }
        );
    }

    /// The details say where the file really ends without a newline, and only there.
    #[test]
    fn edit_details_mark_a_missing_newline_only_at_the_end_of_the_file() {
        let flags = |new_text: &str, old: &str, new: &str| {
            let pos = new_text.find(new).unwrap();
            let old_text = new_text.replacen(new, old, 1);
            let d = build_edit_details(
                (&old_text, &old_text),
                (new_text, new_text),
                &[pos],
                &[old.len()],
                new.len(),
                3,
            )
            .remove(0);
            (d.old_ends_without_newline, d.new_ends_without_newline)
        };
        assert_eq!(flags("first\nnew", "old", "new"), (true, true));
        assert_eq!(flags("first\nnew\n", "old\n", "new\n"), (false, false));
        // The old file ended without one, the edit added it.
        assert_eq!(flags("first\nnew\n", "old", "new\n"), (true, false));
        // Far from the end: the snippet's last line is not the file's.
        let long = "new\n1\n2\n3\n4\n5";
        assert_eq!(flags(long, "old", "new"), (false, false));
        // Within the context lines of an end without a newline.
        assert_eq!(flags("new\n1\n2", "old", "new"), (true, true));
    }

    #[test]
    fn test_replace_using_positions() {
        let text = "hello world, hello again";
        let positions = vec![0, 13];
        let (new_text, new_positions) = replace_using_positions(text, &positions, "hello", "hi");
        assert_eq!(new_text, "hi world, hi again");
        assert_eq!(new_positions, vec![0, 10]);
    }

    // ── Normalized matching helpers ─────────────────────────────────────

    fn unwrap_matches(result: NormalizedMatchResult) -> Vec<NormalizedMatch> {
        match result {
            NormalizedMatchResult::Matches(m) => m,
            other => panic!("Expected Matches, got {:?}", other),
        }
    }

    #[test]
    fn normalized_match_smart_quotes() {
        let text = "say \u{201C}hello\u{201D} world";
        let matches = unwrap_matches(find_normalized_match_positions(text, "\"hello\""));
        assert_eq!(matches.len(), 1);
        let m = &matches[0];
        assert_eq!(
            &text[m.original_start..m.original_start + m.original_len],
            "\u{201C}hello\u{201D}"
        );
    }

    #[test]
    fn normalized_match_em_dash() {
        let text = "foo\u{2014}bar";
        let matches = unwrap_matches(find_normalized_match_positions(text, "foo--bar"));
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn normalized_match_nbsp() {
        let text = "hello\u{00A0}world";
        let matches = unwrap_matches(find_normalized_match_positions(text, "hello world"));
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn normalized_match_ellipsis() {
        let text = "wait\u{2026}";
        let matches = unwrap_matches(find_normalized_match_positions(text, "wait..."));
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn normalized_match_returns_no_match_for_unrelated() {
        assert_eq!(
            find_normalized_match_positions("hello world", "xyz"),
            NormalizedMatchResult::NoMatch
        );
    }

    #[test]
    fn normalized_match_pure_ascii_still_works() {
        let matches = unwrap_matches(find_normalized_match_positions("hello world", "hello"));
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].original_start, 0);
        assert_eq!(matches[0].original_len, 5);
    }

    #[test]
    fn normalized_match_multiple_occurrences() {
        let text = "\u{201C}a\u{201D} and \u{201C}b\u{201D}";
        let matches = unwrap_matches(find_normalized_match_positions(text, "\"a\""));
        assert_eq!(matches.len(), 1);
    }

    #[test]
    fn normalized_match_empty_pattern_returns_no_match() {
        assert_eq!(
            find_normalized_match_positions("hello", ""),
            NormalizedMatchResult::NoMatch
        );
    }

    // ── Partial-expansion rejection ─────────────────────────────────────

    #[test]
    fn partial_expansion_dash_inside_em_dash_rejected() {
        let text = "\u{2014}";
        assert_eq!(
            find_normalized_match_positions(text, "-"),
            NormalizedMatchResult::Ambiguous,
            "partial match inside em-dash must be Ambiguous"
        );
    }

    #[test]
    fn partial_expansion_dot_inside_ellipsis_rejected() {
        let text = "\u{2026}";
        assert_eq!(
            find_normalized_match_positions(text, "."),
            NormalizedMatchResult::Ambiguous,
            "partial match inside ellipsis must be Ambiguous"
        );
    }

    #[test]
    fn partial_expansion_double_dot_inside_ellipsis_rejected() {
        let text = "\u{2026}";
        assert_eq!(
            find_normalized_match_positions(text, ".."),
            NormalizedMatchResult::Ambiguous,
        );
    }

    #[test]
    fn full_expansion_em_dash_accepted() {
        let text = "a\u{2014}b";
        let matches = unwrap_matches(find_normalized_match_positions(text, "--"));
        assert_eq!(matches.len(), 1);
        assert_eq!(
            &text[matches[0].original_start..matches[0].original_start + matches[0].original_len],
            "\u{2014}"
        );
    }

    #[test]
    fn full_expansion_ellipsis_accepted() {
        let text = "a\u{2026}b";
        let matches = unwrap_matches(find_normalized_match_positions(text, "..."));
        assert_eq!(matches.len(), 1);
    }

    // ── Replace with new return type ────────────────────────────────────

    #[test]
    fn replace_normalized_matches_basic() {
        let text = "say \u{201C}hello\u{201D} world";
        let matches = unwrap_matches(find_normalized_match_positions(text, "\"hello\""));
        let (new_text, new_positions) = replace_normalized_matches(text, &matches, "\"goodbye\"");
        assert_eq!(new_text, "say \"goodbye\" world");
        assert_eq!(new_positions.len(), 1);
    }

    #[test]
    fn replace_normalized_matches_preserves_surrounding() {
        let text = "before \u{201C}target\u{201D} after";
        let matches = unwrap_matches(find_normalized_match_positions(text, "\"target\""));
        let (new_text, _) = replace_normalized_matches(text, &matches, "\"replaced\"");
        assert!(new_text.starts_with("before "));
        assert!(new_text.ends_with(" after"));
        assert!(new_text.contains("\"replaced\""));
    }

    #[test]
    fn replace_normalized_matches_at_end_of_string() {
        let text = "prefix\u{2026}";
        let matches = unwrap_matches(find_normalized_match_positions(text, "prefix..."));
        let (new_text, _) = replace_normalized_matches(text, &matches, "done");
        assert_eq!(new_text, "done");
    }

    #[test]
    fn replace_normalized_result_is_valid_utf8() {
        let text = "a\u{201C}b\u{2014}c\u{00A0}d";
        let matches = unwrap_matches(find_normalized_match_positions(text, "\"b--c d"));
        let (new_text, _) = replace_normalized_matches(text, &matches, "replaced");
        assert_eq!(new_text, "areplaced");
    }
}
