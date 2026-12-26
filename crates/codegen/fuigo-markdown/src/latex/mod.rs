//! Best-effort conversion of LaTeX math to Unicode plain text.
//!
//! Converts TeX math source (the content of `$...$`, `$$...$$`, `\(...\)`, `\[...\]`) into a readable Unicode approximation for terminal display:
//!
//! - Greek letters and symbol commands (`\alpha` → `α`, `\le` → `≤`, …)
//! - Superscripts/subscripts (`x^2` → `x²`, `a_1` → `a₁`) with `^(...)`/`_(...)` fallback when a char has no Unicode script form
//! - Fractions (`\frac{1}{2}` → `½`, `\frac{a+b}{c}` → `(a+b)/c`)
//! - Roots (`\sqrt{x}` → `√x`, `\sqrt[3]{x}` → `∛x`)
//! - Alphabets (`\mathbb{R}` → `ℝ`, `\mathcal{L}` → `ℒ`, `\mathbf{v}` → `𝐯`)
//! - Accents via combining marks (`\hat{x}` → `x̂`, `\vec{v}` → `v⃗`)
//! - Environments (`aligned`, `cases`, `pmatrix`, …) → multi-line layout
//!
//! The converter never panics and always produces *some* output (unknown commands degrade to their bare name).
//! Callers decide whether to use the conversion or fall back to raw TeX source.

mod commands;
mod cursor;
mod environments;
mod math_box;
mod symbols;

#[cfg(test)]
mod tests;

use commands::render_sequence;
use cursor::Cursor;
use math_box::MathBox;

/// Inputs larger than this are not converted (callers fall back to raw display).
/// Guards the streaming hot path: the tail is re-rendered on every chunk, so conversion cost must stay trivially small.
pub(crate) const MAX_MATH_SOURCE_LEN: usize = 4096;

/// Most bytes one conversion may emit, intermediate atoms included.
/// A backstop: input that would render larger than this shows as raw source instead of growing without bound.
const MAX_OUTPUT_BYTES: usize = 64 * MAX_MATH_SOURCE_LEN;

thread_local! {
    /// Output bytes the conversion running on this thread may still emit; `None` once it ran out.
    static OUTPUT_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(Some(usize::MAX)) };
}

/// Take `bytes` from the running conversion's output budget.
/// `false` once the budget is spent: the caller appends nothing, and the conversion returns `None`.
fn charge_output(bytes: usize) -> bool {
    OUTPUT_LEFT.with(|left| match left.get() {
        Some(n) if n >= bytes => {
            left.set(Some(n - bytes));
            true
        }
        _ => {
            left.set(None);
            false
        }
    })
}

/// Hard cap on group-nesting recursion.
/// Inputs deeper than this render their remaining content flatly rather than recursing further.
const MAX_DEPTH: usize = 32;

/// Convert inline math to a single-line Unicode string.
///
/// Row separators (`\\`) collapse to `; ` and multi-row environments render single-row, so inline math never introduces a line break mid-paragraph.
/// Returns `None` when the source or its rendering is too large to convert (see [`MAX_MATH_SOURCE_LEN`], [`MAX_OUTPUT_BYTES`]).
pub(crate) fn latex_to_unicode_inline(src: &str) -> Option<String> {
    if src.len() > MAX_MATH_SOURCE_LEN {
        return None;
    }
    let lines = convert(src, true)?;
    let joined = lines
        .iter()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
    Some(joined)
}

/// Convert display math to one or more Unicode lines.
///
/// Lines come from `\\` row separators and multi-row environments, which lay out as 2D boxes anchored to the surrounding flow (see [`MathBox`]).
/// Leading whitespace is structural (box alignment) and preserved; only line ends are trimmed.
/// Returns `None` when the source or its rendering is too large to convert, and an empty `Vec` when the math has no visible content.
/// Callers should fall back in both cases.
pub(crate) fn latex_to_unicode_display(src: &str) -> Option<Vec<String>> {
    if src.len() > MAX_MATH_SOURCE_LEN {
        return None;
    }
    let lines: Vec<String> = convert(src, false)?
        .into_iter()
        .map(|l| l.trim_end().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    Some(lines)
}

/// Run the converter and return the output lines, or `None` when the rendering outgrew [`MAX_OUTPUT_BYTES`].
fn convert(src: &str, flat: bool) -> Option<Vec<String>> {
    convert_within(src, flat, MAX_OUTPUT_BYTES)
}

fn convert_within(src: &str, flat: bool, budget: usize) -> Option<Vec<String>> {
    OUTPUT_LEFT.with(|left| left.set(Some(budget)));
    let mut cursor = Cursor::new(src);
    let mut out = MathBox::new(flat);
    render_sequence(&mut cursor, &mut out, 0, Mode::Math, None);
    let spent = OUTPUT_LEFT
        .with(|left| left.replace(Some(usize::MAX)))
        .is_none();
    (!spent).then(|| out.into_lines())
}

/// Rendering mode: math mode applies typographic substitutions (`-` → `−`, `'` → `′`) that text fragments (`\text{...}`) must not receive.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Mode {
    Math,
    Text,
}
