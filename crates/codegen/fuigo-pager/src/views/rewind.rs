use crossterm::event::{KeyCode, KeyEvent};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use crate::render::SafeBuf;
use crate::theme::Theme;
use crate::views::prompt_widget::StashedPrompt;

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct RewindPointInfo {
    #[serde(alias = "promptIndex")]
    pub prompt_index: usize,
    #[serde(default, alias = "createdAt")]
    pub created_at: String,
    #[serde(default, alias = "numFileSnapshots")]
    pub num_file_snapshots: usize,
    #[serde(default, alias = "promptPreview")]
    pub prompt_preview: Option<String>,
    #[serde(default, alias = "hasFileChanges")]
    pub has_file_changes: bool,
    /// Files shell commands changed in this turn that a rewind restores (F3 §3.6).
    #[serde(default, alias = "shellFiles")]
    pub shell_files: usize,
    /// A command ran in this turn and its changes were not saved: they stay as they are (P-29).
    #[serde(default, alias = "shellUnknown")]
    pub shell_unknown: bool,
    /// Why, when `shell_unknown`.
    #[serde(default, alias = "shellNote")]
    pub shell_note: Option<String>,
}

/// A file a rewind leaves as it is, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct NotRestoredFile {
    pub path: String,
    #[serde(default)]
    pub reason: String,
}

/// HEAD before and after the undone turns' commands.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct HeadMoved {
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RewindPointsResponse {
    #[serde(alias = "rewindPoints")]
    pub rewind_points: Vec<RewindPointInfo>,
    /// An unused undo record exists: the picker offers `u`.
    #[serde(default, alias = "undoAvailable")]
    pub undo_available: bool,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct RewindResponse {
    pub success: bool,
    #[serde(alias = "targetPromptIndex")]
    pub target_prompt_index: usize,
    #[serde(default, alias = "revertedFiles")]
    pub reverted_files: Vec<String>,
    #[serde(default, alias = "cleanFiles")]
    pub clean_files: Vec<String>,
    #[serde(default)]
    pub conflicts: Vec<RewindConflictInfo>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default, alias = "promptText")]
    pub prompt_text: Option<String>,
    /// Estimated context size after a conversation rewind, for the footer.
    #[serde(default, alias = "contextTokens")]
    pub context_tokens: Option<u64>,
    /// Files shell commands changed that the rewind leaves as they are, with why.
    #[serde(default, alias = "notRestored")]
    pub not_restored: Vec<NotRestoredFile>,
    /// A command in the undone turns moved HEAD (files were restored; HEAD and the index were not).
    #[serde(default, alias = "headMoved")]
    pub head_moved: Option<HeadMoved>,
    /// Files restored with no identity check (an older record, a client's file system, Windows).
    #[serde(default)]
    pub unchecked: Vec<String>,
    /// Paths the rewind deleted (files a command made that did not exist before).
    #[serde(default, alias = "deletedFiles")]
    pub deleted_files: Vec<String>,
    /// The rewind saved copies first: `u` in /rewind puts them back.
    #[serde(default, alias = "undoAvailable")]
    pub undo_available: bool,
    /// Files restored without a saved copy, so undo cannot bring their newer bytes back.
    #[serde(default, alias = "noUndo")]
    pub no_undo: Vec<String>,
}

/// A path an undo leaves as it is: it changed since the rewind.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct UndoSkip {
    pub path: String,
    #[serde(default)]
    pub reason: String,
    /// Where the saved copy goes beside it (a new name, never an existing file); `None` = no copy can be written.
    #[serde(default)]
    pub copy: Option<String>,
}

/// The engine's answer to `fuigo/rewind/undo`, for a preview (`run: false`) or a run.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Deserialize)]
pub struct RewindUndoResponse {
    #[serde(default)]
    pub success: bool,
    #[serde(default)]
    pub available: bool,
    #[serde(default, alias = "writeBack")]
    pub write_back: Vec<String>,
    #[serde(default)]
    pub skipped: Vec<UndoSkip>,
    #[serde(default)]
    pub error: Option<String>,
}

/// What a rewind restores. Mirrors the engine's `RewindMode` (`fuigo-shell` `acp_types`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindScope {
    /// Conversation and files (the engine default).
    All,
    ConversationOnly,
    FilesOnly,
}

impl RewindScope {
    pub fn wire(self) -> &'static str {
        match self {
            RewindScope::All => "all",
            RewindScope::ConversationOnly => "conversation_only",
            RewindScope::FilesOnly => "files_only",
        }
    }
}

/// The answer to a "files changed outside Fuigo" prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    /// Restore everything else; overwrite only the files toggled to overwrite, keep the rest (the default).
    RestoreKeepMarked,
    /// Restore the checkpoint over every listed file (the engine's `force`).
    OverwriteAll,
    /// Rewind the conversation and leave every file as it is.
    KeepFiles,
    Cancel,
}

/// Rows of the conflict prompt for `scope` (after the file rows): key, label, choice. `KeepFiles` only makes sense
/// when the conversation also rewinds.
pub fn conflict_options(scope: RewindScope, files: usize) -> Vec<(char, String, ConflictChoice)> {
    let mut rows = vec![
        (
            'r',
            "Restore the rest, keep the marked files (Recommended)".to_string(),
            ConflictChoice::RestoreKeepMarked,
        ),
        (
            'o',
            format!("Overwrite all {files}"),
            ConflictChoice::OverwriteAll,
        ),
    ];
    if scope == RewindScope::All {
        rows.push((
            'c',
            "Conversation only".to_string(),
            ConflictChoice::KeepFiles,
        ));
    }
    rows.push(('n', "Cancel".to_string(), ConflictChoice::Cancel));
    rows
}

/// File rows the conflict prompt shows at once; the list scrolls past this.
const CONFLICT_LIST_MAX: usize = 6;

/// (first listed conflict, how many are listed): a window over the file rows that keeps the cursor on screen.
fn conflict_window(files: usize, active_idx: usize) -> (usize, usize) {
    let shown = files.min(CONFLICT_LIST_MAX);
    let start = if active_idx < files {
        (active_idx + 1).saturating_sub(shown)
    } else {
        0
    };
    (start, shown)
}

/// Rows the conflict prompt's cursor walks: one per file, then the options.
fn conflict_rows(conflicts: &[RewindConflictInfo], scope: RewindScope) -> usize {
    conflicts.len() + conflict_options(scope, conflicts.len()).len()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct RewindConflictInfo {
    pub path: String,
    #[serde(alias = "conflictType")]
    pub conflict_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewindPhase {
    Loading,
    Picker {
        points: Vec<RewindPointInfo>,
        selected: usize,
        /// An unused undo record exists: the footer key `u` (not a row) undoes the last rewind.
        undo: bool,
    },
    CancelOffer {
        active_idx: usize,
    },
    /// Confirm before executing a conversation-only rewind.
    Confirm {
        target_prompt_index: usize,
        active_idx: usize,
        prompt_preview: Option<String>,
        /// Commands in the undone turns changed files Fuigo did not save (F3 §3.6): the line that says so.
        shell_note: Option<String>,
    },
    Executing {
        target_prompt_index: usize,
    },
    /// Dry run (`force: false`) asking the engine which files would change and which were edited outside Fuigo.
    Previewing {
        target_prompt_index: usize,
        scope: RewindScope,
    },
    /// Files changed outside Fuigo since the checkpoint; nothing is overwritten until the user says so.
    /// The cursor walks one row per file (Space or Enter toggles keep/overwrite; every file starts as keep), then the
    /// options; it starts on the first option.
    Conflicts {
        target_prompt_index: usize,
        scope: RewindScope,
        conflicts: Vec<RewindConflictInfo>,
        /// Per file: overwrite it (`true`) or keep it (`false`, the default).
        overwrite: Vec<bool>,
        active_idx: usize,
    },
    /// Asking the engine what an undo would write back.
    UndoPreviewing,
    /// What an undo writes back and what it leaves (with where each saved copy goes); Enter runs it, Esc backs out.
    UndoConfirm {
        response: RewindUndoResponse,
    },
    Undoing,
    Error {
        message: String,
    },
}

#[derive(Debug)]
pub struct RewindState {
    pub phase: RewindPhase,
    pub anchor_entry_idx: usize,
    pub stashed_draft: Option<StashedPrompt>,
    pub selected_prompt_index: Option<usize>,
}

impl RewindState {
    pub fn new_cancel_offer(
        anchor: usize,
        draft: Option<StashedPrompt>,
        selected_prompt_index: Option<usize>,
    ) -> Self {
        Self {
            phase: RewindPhase::CancelOffer { active_idx: 0 },
            anchor_entry_idx: anchor,
            stashed_draft: draft,
            selected_prompt_index,
        }
    }
}

pub enum RewindInput {
    Dismissed,
    CancelTurnThenProceed,
    DismissError,
    Confirm(usize),
    /// Execute this rewind and turn off confirm-before-rewind.
    ConfirmNeverAsk(usize),
    /// Execute this rewind with an explicit scope (not the default of conversation and files).
    ConfirmScoped(usize, RewindScope),
    Conflict(ConflictChoice),
    PickerSelect(usize),
    /// Toggle keep/overwrite on the conflict file row under the cursor.
    ToggleConflict,
    /// `u` in the picker: show what the undo of the last rewind would do.
    UndoPreview,
    /// Run the undo just previewed.
    UndoRun,
    MoveUp,
    MoveDown,
    ConfirmCursor,
    Consumed,
}

/// Where the confirm dialog says exactly which files "files" covers (file tools and, in a git folder, shell commands).
pub(crate) const REWIND_SCOPE_NOTE: [&str; 3] = [
    "Files: undoes Fuigo's tool and command changes; asks first if you edited them since.",
    "Ignored files, files outside this folder and edits made outside Fuigo are not tracked.",
    "If a command moved an unsaved file onto a saved name, the moved file is not restored.",
];

/// The confirm line when commands in the undone turns changed files Fuigo did not save; `None` when every such turn
/// was saved.
pub fn shell_unknown_note(points: &[RewindPointInfo], target: usize) -> Option<String> {
    let reasons: Vec<&str> = points
        .iter()
        .filter(|p| p.prompt_index >= target && p.shell_unknown)
        .map(|p| p.shell_note.as_deref().unwrap_or("not saved"))
        .collect();
    let first = reasons.first()?;
    let reason = if reasons.iter().all(|r| r == first) {
        (*first).to_string()
    } else {
        "several reasons".to_string()
    };
    Some(format!(
        "Commands in these turns changed files Fuigo did not save ({reason}). Those files stay as they are."
    ))
}
const CANCEL_OFFER_OPTIONS: usize = 2;
/// Yes (conversation and files) / Yes, conversation only / Yes, files only / Yes, and don't ask again / No.
const CONFIRM_OPTIONS: usize = 5;

pub fn handle_rewind_key(state: &RewindState, key: &KeyEvent) -> RewindInput {
    if key.kind == crossterm::event::KeyEventKind::Release {
        return RewindInput::Consumed;
    }
    match &state.phase {
        RewindPhase::Picker {
            points,
            selected,
            undo,
        } => match key.code {
            KeyCode::Char('j') | KeyCode::Down => RewindInput::MoveDown,
            KeyCode::Char('k') | KeyCode::Up => RewindInput::MoveUp,
            KeyCode::Char('u') if *undo => RewindInput::UndoPreview,
            KeyCode::Enter => {
                if let Some(p) = points.get(*selected) {
                    RewindInput::PickerSelect(p.prompt_index)
                } else {
                    RewindInput::Consumed
                }
            }
            KeyCode::Esc => RewindInput::Dismissed,
            _ => RewindInput::Consumed,
        },
        RewindPhase::CancelOffer { .. } => match key.code {
            KeyCode::Char('y') => RewindInput::CancelTurnThenProceed,
            KeyCode::Char('n') => RewindInput::Dismissed,
            KeyCode::Char('j') | KeyCode::Down => RewindInput::MoveDown,
            KeyCode::Char('k') | KeyCode::Up => RewindInput::MoveUp,
            KeyCode::Enter => RewindInput::ConfirmCursor,
            KeyCode::Esc => RewindInput::Dismissed,
            _ => RewindInput::Consumed,
        },
        RewindPhase::Confirm {
            target_prompt_index,
            ..
        } => match key.code {
            KeyCode::Char('y') => RewindInput::Confirm(*target_prompt_index),
            KeyCode::Char('c') => {
                RewindInput::ConfirmScoped(*target_prompt_index, RewindScope::ConversationOnly)
            }
            KeyCode::Char('f') => {
                RewindInput::ConfirmScoped(*target_prompt_index, RewindScope::FilesOnly)
            }
            KeyCode::Char('n') => RewindInput::Dismissed,
            KeyCode::Char('a') => RewindInput::ConfirmNeverAsk(*target_prompt_index),
            KeyCode::Char('j') | KeyCode::Down => RewindInput::MoveDown,
            KeyCode::Char('k') | KeyCode::Up => RewindInput::MoveUp,
            KeyCode::Enter => RewindInput::ConfirmCursor,
            KeyCode::Esc => RewindInput::Dismissed,
            _ => RewindInput::Consumed,
        },
        RewindPhase::Conflicts {
            scope,
            conflicts,
            active_idx,
            ..
        } => match key.code {
            KeyCode::Char('j') | KeyCode::Down => RewindInput::MoveDown,
            KeyCode::Char('k') | KeyCode::Up => RewindInput::MoveUp,
            KeyCode::Char(' ') if *active_idx < conflicts.len() => RewindInput::ToggleConflict,
            KeyCode::Enter => RewindInput::ConfirmCursor,
            KeyCode::Esc => RewindInput::Conflict(ConflictChoice::Cancel),
            KeyCode::Char(c) => conflict_options(*scope, conflicts.len())
                .into_iter()
                .find(|(k, _, _)| *k == c)
                .map_or(RewindInput::Consumed, |(_, _, choice)| {
                    RewindInput::Conflict(choice)
                }),
            _ => RewindInput::Consumed,
        },
        RewindPhase::UndoConfirm { response } => match key.code {
            KeyCode::Enter if response.success => RewindInput::UndoRun,
            KeyCode::Esc | KeyCode::Enter => RewindInput::Dismissed,
            _ => RewindInput::Consumed,
        },
        RewindPhase::Error { .. } => match key.code {
            KeyCode::Esc | KeyCode::Enter => RewindInput::DismissError,
            _ => RewindInput::Consumed,
        },
        RewindPhase::Loading | RewindPhase::UndoPreviewing => match key.code {
            KeyCode::Esc => RewindInput::Dismissed,
            _ => RewindInput::Consumed,
        },
        RewindPhase::Executing { .. } | RewindPhase::Previewing { .. } | RewindPhase::Undoing => {
            RewindInput::Consumed
        }
    }
}

pub fn move_cursor(phase: &mut RewindPhase, delta: i32) {
    match phase {
        RewindPhase::Picker {
            points, selected, ..
        } => {
            if points.is_empty() {
                return;
            }
            let max = points.len() as i32 - 1;
            let new = (*selected as i32 + delta).clamp(0, max);
            *selected = new as usize;
        }
        RewindPhase::CancelOffer { active_idx } => {
            let new = (*active_idx as i32 + delta).clamp(0, CANCEL_OFFER_OPTIONS as i32 - 1);
            *active_idx = new as usize;
        }
        RewindPhase::Confirm { active_idx, .. } => {
            let new = (*active_idx as i32 + delta).clamp(0, CONFIRM_OPTIONS as i32 - 1);
            *active_idx = new as usize;
        }
        RewindPhase::Conflicts {
            active_idx,
            scope,
            conflicts,
            ..
        } => {
            let max = conflict_rows(conflicts, *scope) as i32 - 1;
            *active_idx = (*active_idx as i32 + delta).clamp(0, max) as usize;
        }
        _ => {}
    }
}

/// Flip keep/overwrite on the conflict file row under the cursor; `false` when the cursor is not on a file row.
pub fn toggle_conflict(phase: &mut RewindPhase) -> bool {
    if let RewindPhase::Conflicts {
        overwrite,
        active_idx,
        ..
    } = phase
        && let Some(o) = overwrite.get_mut(*active_idx)
    {
        *o = !*o;
        return true;
    }
    false
}

pub fn confirm_cursor(phase: &RewindPhase) -> RewindInput {
    match phase {
        RewindPhase::CancelOffer { active_idx } => match active_idx {
            0 => RewindInput::CancelTurnThenProceed,
            _ => RewindInput::Dismissed,
        },
        RewindPhase::Confirm {
            target_prompt_index,
            active_idx,
            ..
        } => match active_idx {
            0 => RewindInput::Confirm(*target_prompt_index),
            1 => RewindInput::ConfirmScoped(*target_prompt_index, RewindScope::ConversationOnly),
            2 => RewindInput::ConfirmScoped(*target_prompt_index, RewindScope::FilesOnly),
            3 => RewindInput::ConfirmNeverAsk(*target_prompt_index),
            _ => RewindInput::Dismissed,
        },
        RewindPhase::Conflicts {
            scope,
            active_idx,
            conflicts,
            ..
        } => match active_idx.checked_sub(conflicts.len()) {
            None => RewindInput::ToggleConflict,
            Some(i) => conflict_options(*scope, conflicts.len())
                .get(i)
                .map_or(RewindInput::Consumed, |(_, _, choice)| {
                    RewindInput::Conflict(*choice)
                }),
        },
        RewindPhase::UndoConfirm { response } if response.success => RewindInput::UndoRun,
        RewindPhase::UndoConfirm { .. } => RewindInput::Dismissed,
        _ => RewindInput::Consumed,
    }
}

/// Hit-test a screen position against the rewind overlay's clickable rows.
///
/// Returns the logical cursor index under `(col, row)` for the current phase, or `None` if the position is not on a selectable row.
///
/// IMPORTANT: the row geometry here mirrors `render_rewind_overlay`.
/// Keep this, `render_rewind_overlay`, and `rewind_overlay_height` in sync when changing layout.
pub fn rewind_row_at(phase: &RewindPhase, area: Rect, col: u16, row: u16) -> Option<usize> {
    if area.height == 0 || area.width < 10 {
        return None;
    }
    if col < area.x || col >= area.x + area.width {
        return None;
    }
    if row < area.y || row >= area.y + area.height {
        return None;
    }
    match phase {
        RewindPhase::Picker {
            points, selected, ..
        } => crate::views::overlay_list::ListOverlay {
            len: points.len(),
            selected: *selected,
        }
        .row_at(area, col, row),
        RewindPhase::CancelOffer { .. } => match row.checked_sub(area.y + 3) {
            Some(0) => Some(0),
            Some(1) => Some(1),
            _ => None,
        },
        RewindPhase::Confirm { .. } => match row.checked_sub(area.y + 2) {
            Some(i) if (i as usize) < CONFIRM_OPTIONS => Some(i as usize),
            _ => None,
        },
        RewindPhase::Conflicts {
            conflicts,
            scope,
            active_idx,
            ..
        } => {
            let (start, shown) = conflict_window(conflicts.len(), *active_idx);
            let i = row.checked_sub(area.y + 2)? as usize;
            if i < shown {
                Some(start + i)
            } else {
                let opt = i - shown;
                (opt < conflict_options(*scope, conflicts.len()).len())
                    .then_some(conflicts.len() + opt)
            }
        }
        RewindPhase::Error { .. } => {
            if row == area.y + 3 {
                Some(0)
            } else {
                None
            }
        }
        RewindPhase::Loading
        | RewindPhase::Executing { .. }
        | RewindPhase::Previewing { .. }
        | RewindPhase::UndoPreviewing
        | RewindPhase::UndoConfirm { .. }
        | RewindPhase::Undoing => None,
    }
}

/// Move the overlay cursor/selection to `idx` (used by mouse hover/click).
/// Returns `true` if the stored cursor changed.
pub fn set_rewind_cursor(phase: &mut RewindPhase, idx: usize) -> bool {
    match phase {
        RewindPhase::Picker {
            points, selected, ..
        } => {
            if points.is_empty() {
                return false;
            }
            let new = idx.min(points.len() - 1);
            if *selected != new {
                *selected = new;
                true
            } else {
                false
            }
        }
        RewindPhase::CancelOffer { active_idx } => {
            let new = idx.min(CANCEL_OFFER_OPTIONS - 1);
            if *active_idx != new {
                *active_idx = new;
                true
            } else {
                false
            }
        }
        RewindPhase::Confirm { active_idx, .. } => {
            let new = idx.min(CONFIRM_OPTIONS - 1);
            if *active_idx != new {
                *active_idx = new;
                true
            } else {
                false
            }
        }
        RewindPhase::Conflicts {
            active_idx,
            scope,
            conflicts,
            ..
        } => {
            let new = idx.min(conflict_rows(conflicts, *scope) - 1);
            if *active_idx != new {
                *active_idx = new;
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

/// The activation input for the current cursor position, equivalent to pressing Enter on the focused row. Used by mouse-click handling.
pub fn rewind_activate(phase: &RewindPhase) -> RewindInput {
    match phase {
        RewindPhase::Picker {
            points, selected, ..
        } => points
            .get(*selected)
            .map(|p| RewindInput::PickerSelect(p.prompt_index))
            .unwrap_or(RewindInput::Consumed),
        RewindPhase::Error { .. } => RewindInput::DismissError,
        other => confirm_cursor(other),
    }
}

pub fn rewind_overlay_height(phase: &RewindPhase, screen_h: u16) -> u16 {
    let content = match phase {
        RewindPhase::Loading | RewindPhase::UndoPreviewing | RewindPhase::Undoing => 2,
        RewindPhase::Picker {
            points, selected, ..
        } => {
            return crate::views::overlay_list::ListOverlay {
                len: points.len(),
                selected: *selected,
            }
            .height(screen_h);
        }
        RewindPhase::CancelOffer { .. } => 5,
        RewindPhase::Executing { .. } | RewindPhase::Previewing { .. } => 2,
        RewindPhase::Confirm { shell_note, .. } => 9 + u16::from(shell_note.is_some()),
        RewindPhase::Conflicts {
            conflicts, scope, ..
        } => {
            let shown = conflicts.len().min(CONFLICT_LIST_MAX);
            (1 + shown + conflict_options(*scope, conflicts.len()).len()) as u16
        }
        RewindPhase::UndoConfirm { response } => undo_lines(response).len() as u16,
        RewindPhase::Error { .. } => 4,
    };
    content + 1
}

pub fn render_rewind_overlay(buf: &mut Buffer, area: Rect, phase: &RewindPhase, focused: bool) {
    if area.height == 0 || area.width < 10 {
        return;
    }

    let theme = Theme::current();
    let bg = theme.bg_light;

    buf.set_style(area, Style::default().bg(bg));

    let accent_style = Style::default().fg(theme.accent_user);
    for row in area.y..area.y + area.height {
        if let Some(cell) = buf.cell_mut((area.x, row)) {
            cell.set_symbol(crate::glyphs::accent_bar());
            cell.set_style(accent_style);
        }
    }

    let content_x = area.x + 3;
    let content_w = area.width.saturating_sub(5);

    let title_style = Style::default()
        .fg(theme.accent_user)
        .add_modifier(Modifier::BOLD);

    match phase {
        RewindPhase::Loading | RewindPhase::UndoPreviewing | RewindPhase::Undoing => {
            let y = area.y + 1;
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled(
                    match phase {
                        RewindPhase::Loading => "Loading rewind points...",
                        RewindPhase::UndoPreviewing => "Checking what undo would write back...",
                        _ => "Undoing the last rewind...",
                    },
                    Style::default().fg(theme.gray),
                )),
                content_w,
            );
        }
        RewindPhase::UndoConfirm { response } => {
            for (i, (text, title)) in undo_lines(response).into_iter().enumerate() {
                let y = area.y + 1 + i as u16;
                if y >= area.y + area.height {
                    break;
                }
                let style = if title {
                    title_style
                } else {
                    Style::default().fg(theme.text_primary)
                };
                let text: String =
                    fuigo_pager_render::util::truncate_to_width(&text, content_w as usize)
                        .into_owned();
                buf.set_line_safe(
                    content_x,
                    y,
                    &Line::from(Span::styled(text, style)),
                    content_w,
                );
            }
        }
        RewindPhase::Picker {
            points,
            selected,
            undo,
        } => {
            // Shared list-overlay frame and row geometry (also used by /jump)
            // It applies the unfocus dim itself, so return before the shared blend at the bottom of this function
            crate::views::overlay_list::ListOverlay {
                len: points.len(),
                selected: *selected,
            }
            .render(buf, area, picker_title(*undo), focused, |i, ctx| {
                let point = &points[i];
                let dot_style = Style::default().fg(theme.gray).bg(ctx.row_bg);
                let preview: String = crate::render::line_utils::truncate_str(
                    point.prompt_preview.as_deref().unwrap_or("(no preview)"),
                    ctx.content_width.saturating_sub(8) as usize,
                );
                let text_style = Style::default()
                    .fg(theme.text_primary)
                    .bg(ctx.row_bg)
                    .add_modifier(if ctx.is_cursor {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    });

                let mut spans = vec![
                    Span::styled("\u{00B7} ", dot_style),
                    Span::styled(preview, text_style),
                ];
                if let Some(shell) = shell_row_label(point) {
                    spans.push(Span::styled(
                        format!("  {shell}"),
                        Style::default().fg(theme.gray).bg(ctx.row_bg).add_modifier(
                            if point.shell_unknown {
                                Modifier::DIM
                            } else {
                                Modifier::empty()
                            },
                        ),
                    ));
                }
                Line::from(spans)
            });
            return;
        }
        RewindPhase::CancelOffer { active_idx } => {
            let mut y = area.y + 1;
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled("A turn is currently running.", title_style)),
                content_w,
            );
            y += 1;
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled(
                    "Would you like to cancel it before rewinding?",
                    Style::default().fg(theme.gray),
                )),
                content_w,
            );
            y += 1;
            render_radio_row(
                buf,
                content_x,
                y,
                content_w,
                'y',
                "Cancel turn and rewind",
                *active_idx == 0,
                focused,
                &theme,
            );
            y += 1;
            render_radio_row(
                buf,
                content_x,
                y,
                content_w,
                'n',
                "Let it finish",
                *active_idx == 1,
                focused,
                &theme,
            );
        }
        RewindPhase::Executing { .. } | RewindPhase::Previewing { .. } => {
            let y = area.y + 1;
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled(
                    if matches!(phase, RewindPhase::Previewing { .. }) {
                        "Checking files..."
                    } else {
                        "Rewinding..."
                    },
                    Style::default().fg(theme.gray),
                )),
                content_w,
            );
        }
        RewindPhase::Confirm {
            active_idx,
            prompt_preview,
            shell_note,
            ..
        } => {
            let mut y = area.y + 1;
            let preview_text = prompt_preview.as_deref().unwrap_or("this turn");
            let prefix = "Rewind conversation to \u{201C}";
            let suffix = "\u{201D}?";
            let chrome = prefix.chars().count() + suffix.chars().count();
            let max_preview = (content_w as usize).saturating_sub(chrome + 1);
            let preview_trunc: String = if preview_text.chars().count() > max_preview {
                let truncated: String = preview_text
                    .chars()
                    .take(max_preview.saturating_sub(1))
                    .collect();
                format!("{truncated}\u{2026}")
            } else {
                preview_text.to_string()
            };
            let title = format!("{prefix}{preview_trunc}{suffix}");
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled(title, title_style)),
                content_w,
            );
            y += 1;
            for (n, (key, label)) in [
                ('y', "Yes, rewind conversation and files"),
                ('c', "Yes, conversation only"),
                ('f', "Yes, files only"),
                ('a', "Yes, and don't ask again"),
                ('n', "No"),
            ]
            .into_iter()
            .enumerate()
            {
                render_radio_row(
                    buf,
                    content_x,
                    y,
                    content_w,
                    key,
                    label,
                    *active_idx == n,
                    focused,
                    &theme,
                );
                y += 1;
            }
            for note in REWIND_SCOPE_NOTE
                .iter()
                .copied()
                .chain(shell_note.as_deref())
            {
                buf.set_line_safe(
                    content_x,
                    y,
                    &Line::from(Span::styled(note, Style::default().fg(theme.gray))),
                    content_w,
                );
                y += 1;
            }
        }
        RewindPhase::Conflicts {
            conflicts,
            scope,
            overwrite,
            active_idx,
            ..
        } => {
            let mut y = area.y + 1;
            let (start, shown) = conflict_window(conflicts.len(), *active_idx);
            let title = if conflicts.len() > shown {
                format!(
                    "These files changed outside Fuigo since the checkpoint ({}-{} of {}; Space: keep/overwrite):",
                    start + 1,
                    start + shown,
                    conflicts.len()
                )
            } else {
                "These files changed outside Fuigo since the checkpoint (Space: keep/overwrite):"
                    .to_string()
            };
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled(title, title_style)),
                content_w,
            );
            y += 1;
            for (i, c) in conflicts.iter().enumerate().skip(start).take(shown) {
                let mark = if overwrite.get(i).copied().unwrap_or(false) {
                    "overwrite"
                } else {
                    "keep"
                };
                let label = format!(
                    "[{mark}] {} ({})",
                    c.path,
                    c.conflict_type.replace('_', " ")
                );
                render_radio_row(
                    buf,
                    content_x,
                    y,
                    content_w,
                    ' ',
                    &label,
                    *active_idx == i,
                    focused,
                    &theme,
                );
                y += 1;
            }
            for (n, (key, label, _)) in conflict_options(*scope, conflicts.len())
                .into_iter()
                .enumerate()
            {
                render_radio_row(
                    buf,
                    content_x,
                    y,
                    content_w,
                    key,
                    &label,
                    *active_idx == conflicts.len() + n,
                    focused,
                    &theme,
                );
                y += 1;
            }
        }
        RewindPhase::Error { message } => {
            let mut y = area.y + 1;
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled(
                    "Rewind failed",
                    Style::default()
                        .fg(theme.accent_error)
                        .add_modifier(Modifier::BOLD),
                )),
                content_w,
            );
            y += 1;
            let truncated: String =
                fuigo_pager_render::util::truncate_to_width(message, content_w as usize)
                    .into_owned();
            buf.set_line_safe(
                content_x,
                y,
                &Line::from(Span::styled(
                    truncated,
                    Style::default().fg(theme.text_primary),
                )),
                content_w,
            );
            y += 1;
            render_radio_row(
                buf, content_x, y, content_w, '\x1b', "Dismiss", true, focused, &theme,
            );
        }
    }

    // Unfocus dim: when the prompt area is unfocused (user moved to scrollback), blend foregrounds toward `bg_light` so the panel recedes
    // Mirrors the unfocused prompt widget pattern (see `prompt_widget.rs`)
    if !focused {
        crate::render::color::blend_area(buf, area, Some((bg, 0.66)), None);
    }
}

/// The picker title; with an undo record it names the footer key `u`.
fn picker_title(undo: bool) -> &'static str {
    if undo {
        "Rewind to which turn?  (u: undo the last rewind)"
    } else {
        "Rewind to which turn?"
    }
}

/// The undo confirm's lines (text, is a title): what is written back, what is left (and where its saved copy goes),
/// then the keys. Lists are capped so a large undo cannot fill the screen.
pub fn undo_lines(response: &RewindUndoResponse) -> Vec<(String, bool)> {
    const MAX: usize = 8;
    let mut lines = Vec::new();
    if !response.success {
        lines.push(("Nothing to undo".to_string(), true));
        lines.push((
            response
                .error
                .clone()
                .unwrap_or_else(|| "No rewind to undo.".to_string()),
            false,
        ));
        lines.push(("Esc: back".to_string(), false));
        return lines;
    }
    lines.push((
        "Undo the last rewind? Files only; the conversation stays rewound.".to_string(),
        true,
    ));
    if !response.write_back.is_empty() {
        lines.push(("Writes back:".to_string(), false));
        for p in response.write_back.iter().take(MAX) {
            lines.push((format!("  {p}"), false));
        }
        if response.write_back.len() > MAX {
            lines.push((
                format!("  and {} more", response.write_back.len() - MAX),
                false,
            ));
        }
    }
    if !response.skipped.is_empty() {
        lines.push((
            "Left as they are (changed since the rewind, never overwritten):".to_string(),
            false,
        ));
        for s in response.skipped.iter().take(MAX) {
            let text = match &s.copy {
                Some(copy) => format!("  {} -> saved copy written as {copy}", s.path),
                None => format!("  {} ({})", s.path, s.reason),
            };
            lines.push((text, false));
        }
        if response.skipped.len() > MAX {
            lines.push((
                format!("  and {} more", response.skipped.len() - MAX),
                false,
            ));
        }
    }
    lines.push(("Enter: undo  Esc: back".to_string(), false));
    lines
}

/// The picker row's shell part: `+N shell changes`, or `Shell changes unknown` when a command ran unsaved.
pub fn shell_row_label(point: &RewindPointInfo) -> Option<String> {
    if point.shell_unknown {
        Some("Shell changes unknown".to_string())
    } else if point.shell_files > 0 {
        let word = if point.shell_files == 1 {
            "change"
        } else {
            "changes"
        };
        Some(format!("+{} shell {word}", point.shell_files))
    } else {
        None
    }
}

/// Visible label for sentinel-encoded keys (`Esc`, `Bksp`).
fn key_label(key: char) -> String {
    match key {
        '\x1b' => "Esc".into(),
        '\x08' => "Bksp".into(),
        other => other.to_string(),
    }
}

fn render_radio_row(
    buf: &mut Buffer,
    x: u16,
    y: u16,
    w: u16,
    key: char,
    label: &str,
    is_cursor: bool,
    panel_focused: bool,
    theme: &Theme,
) {
    let bg = if is_cursor && panel_focused {
        theme.bg_visual
    } else {
        theme.bg_light
    };

    let row_rect = Rect {
        x: x.saturating_sub(1),
        y,
        width: w + 2,
        height: 1,
    };
    buf.set_style(row_rect, Style::default().bg(bg));

    let marker = if is_cursor {
        crate::glyphs::filled_dot()
    } else {
        "\u{25CB}"
    };
    let key_display = key_label(key);

    let num_style = Style::default().fg(theme.accent_user).bg(bg);
    let marker_style = if is_cursor {
        Style::default().fg(theme.accent_user).bg(bg)
    } else {
        Style::default().fg(theme.gray).bg(bg)
    };
    let label_style = Style::default()
        .fg(theme.text_primary)
        .bg(bg)
        .add_modifier(if is_cursor {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });

    let line = Line::from(vec![
        Span::styled(format!("{key_display:<4}"), num_style),
        Span::styled(format!("({marker}) "), marker_style),
        Span::styled(label.to_string(), label_style),
    ]);
    buf.set_line_safe(x, y, &line, w);
    // Terminal theme (Reset bands): reverse video; no-op on RGB.
    if is_cursor && panel_focused {
        buf.set_style(row_rect, theme.selection_overlay());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyModifiers};

    fn area() -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 10,
        }
    }

    fn point(prompt_index: usize) -> RewindPointInfo {
        RewindPointInfo {
            prompt_index,
            created_at: String::new(),
            num_file_snapshots: 0,
            prompt_preview: Some(format!("turn {prompt_index}")),
            has_file_changes: false,
            shell_files: 0,
            shell_unknown: false,
            shell_note: None,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::empty(),
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::empty(),
        }
    }

    #[test]
    fn confirm_offers_the_three_scopes_and_says_what_files_covers() {
        let _theme = crate::theme::cache::pin_theme();
        let phase = RewindPhase::Confirm {
            target_prompt_index: 3,
            active_idx: 0,
            prompt_preview: Some("add a test".to_string()),
            shell_note: None,
        };
        let h = rewind_overlay_height(&phase, 40);
        let area = Rect {
            x: 0,
            y: 0,
            width: 90,
            height: h,
        };
        let mut buf = Buffer::empty(area);
        render_rewind_overlay(&mut buf, area, &phase, true);
        let text: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_string())
            .collect();
        assert!(text.contains("conversation and files"), "{text}");
        assert!(text.contains("conversation only"), "{text}");
        assert!(text.contains("files only"), "{text}");
        assert!(text.contains("not tracked"), "{text}");
        assert!(text.contains("No"), "options still fit: {text}");
    }

    #[test]
    fn confirm_keys_pick_the_scope() {
        let st = confirm_state();
        assert!(matches!(
            handle_rewind_key(&st, &key(KeyCode::Char('y'))),
            RewindInput::Confirm(3)
        ));
        assert!(matches!(
            handle_rewind_key(&st, &key(KeyCode::Char('c'))),
            RewindInput::ConfirmScoped(3, RewindScope::ConversationOnly)
        ));
        assert!(matches!(
            handle_rewind_key(&st, &key(KeyCode::Char('f'))),
            RewindInput::ConfirmScoped(3, RewindScope::FilesOnly)
        ));
    }

    fn conflict_phase(scope: RewindScope) -> RewindPhase {
        RewindPhase::Conflicts {
            target_prompt_index: 1,
            scope,
            conflicts: vec![RewindConflictInfo {
                path: "src/a.rs".into(),
                conflict_type: "modified_externally".into(),
            }],
            overwrite: vec![false],
            active_idx: 1,
        }
    }

    #[test]
    fn conflict_prompt_lists_files_and_never_defaults_to_overwrite_by_key_c() {
        let _theme = crate::theme::cache::pin_theme();
        let phase = conflict_phase(RewindScope::All);
        let h = rewind_overlay_height(&phase, 40);
        let area = Rect {
            x: 0,
            y: 0,
            width: 90,
            height: h,
        };
        let mut buf = Buffer::empty(area);
        render_rewind_overlay(&mut buf, area, &phase, true);
        let text: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_string())
            .collect();
        assert!(text.contains("changed outside Fuigo"), "{text}");
        assert!(text.contains("src/a.rs"), "{text}");
        assert!(text.contains("Overwrite"), "{text}");
        assert!(text.contains("Conversation only"), "{text}");
        assert!(text.contains("[keep] src/a.rs"), "{text}");
        let st = RewindState {
            phase,
            anchor_entry_idx: 0,
            stashed_draft: None,
            selected_prompt_index: Some(1),
        };
        assert!(matches!(
            handle_rewind_key(&st, &key(KeyCode::Char('c'))),
            RewindInput::Conflict(ConflictChoice::KeepFiles)
        ));
        assert!(matches!(
            handle_rewind_key(&st, &key(KeyCode::Esc)),
            RewindInput::Conflict(ConflictChoice::Cancel)
        ));
        // Files-only has no "keep files" row: 'c' does nothing there.
        let st = RewindState {
            phase: conflict_phase(RewindScope::FilesOnly),
            anchor_entry_idx: 0,
            stashed_draft: None,
            selected_prompt_index: Some(1),
        };
        assert!(matches!(
            handle_rewind_key(&st, &key(KeyCode::Char('c'))),
            RewindInput::Consumed
        ));
    }

    /// A long conflict list scrolls with the cursor; rows map to files, then to options; Space toggles only files.
    #[test]
    fn a_long_conflict_list_scrolls_and_space_toggles_a_file() {
        let conflicts: Vec<RewindConflictInfo> = (0..10)
            .map(|n| RewindConflictInfo {
                path: format!("f{n}.txt"),
                conflict_type: "modified_externally".into(),
            })
            .collect();
        let mut phase = RewindPhase::Conflicts {
            target_prompt_index: 1,
            scope: RewindScope::All,
            overwrite: vec![false; 10],
            active_idx: 8,
            conflicts,
        };
        let area = Rect::new(0, 0, 60, rewind_overlay_height(&phase, 40));
        assert_eq!(rewind_row_at(&phase, area, 5, 2), Some(3));
        assert_eq!(rewind_row_at(&phase, area, 5, 2 + 6), Some(10));
        let st = RewindState {
            phase: phase.clone(),
            anchor_entry_idx: 0,
            stashed_draft: None,
            selected_prompt_index: Some(1),
        };
        assert!(matches!(
            handle_rewind_key(&st, &key(KeyCode::Char(' '))),
            RewindInput::ToggleConflict
        ));
        assert!(toggle_conflict(&mut phase));
        let RewindPhase::Conflicts { overwrite, .. } = &phase else {
            unreachable!()
        };
        assert!(overwrite[8] && overwrite.iter().filter(|o| **o).count() == 1);
        move_cursor(&mut phase, 5);
        assert!(!toggle_conflict(&mut phase), "an option row is not a file");
    }

    fn confirm_state() -> RewindState {
        RewindState {
            phase: RewindPhase::Confirm {
                target_prompt_index: 3,
                active_idx: 0,
                prompt_preview: None,
                shell_note: None,
            },
            anchor_entry_idx: 0,
            stashed_draft: None,
            selected_prompt_index: Some(3),
        }
    }

    #[test]
    fn picker_row_hit_test_maps_to_point_index() {
        let phase = RewindPhase::Picker {
            points: vec![point(0), point(1), point(2)],
            selected: 0,
            undo: false,
        };
        // Title is at y+1; rows start at y+2.
        assert_eq!(rewind_row_at(&phase, area(), 5, 1), None);
        assert_eq!(rewind_row_at(&phase, area(), 5, 2), Some(0));
        assert_eq!(rewind_row_at(&phase, area(), 5, 4), Some(2));
        // Past the last point.
        assert_eq!(rewind_row_at(&phase, area(), 5, 5), None);
        // Outside the overlay horizontally.
        assert_eq!(rewind_row_at(&phase, area(), 99, 2), None);
    }

    #[test]
    fn cancel_offer_rows() {
        let phase = RewindPhase::CancelOffer { active_idx: 0 };
        assert_eq!(rewind_row_at(&phase, area(), 5, 3), Some(0));
        assert_eq!(rewind_row_at(&phase, area(), 5, 4), Some(1));
        assert_eq!(rewind_row_at(&phase, area(), 5, 5), None);
    }

    #[test]
    fn confirm_rows() {
        let phase = RewindPhase::Confirm {
            target_prompt_index: 0,
            active_idx: 0,
            prompt_preview: None,
            shell_note: None,
        };
        assert_eq!(rewind_row_at(&phase, area(), 5, 2), Some(0));
        assert_eq!(rewind_row_at(&phase, area(), 5, 3), Some(1));
        assert_eq!(rewind_row_at(&phase, area(), 5, 4), Some(2));
        assert_eq!(rewind_row_at(&phase, area(), 5, 5), Some(3));
        assert_eq!(rewind_row_at(&phase, area(), 5, 6), Some(4));
        assert_eq!(rewind_row_at(&phase, area(), 5, 7), None);
    }

    #[test]
    fn error_dismiss_row() {
        let phase = RewindPhase::Error {
            message: "boom".into(),
        };
        assert_eq!(rewind_row_at(&phase, area(), 5, 3), Some(0));
        assert_eq!(rewind_row_at(&phase, area(), 5, 2), None);
    }

    #[test]
    fn non_interactive_phases_have_no_rows() {
        for phase in [
            RewindPhase::Loading,
            RewindPhase::Executing {
                target_prompt_index: 0,
            },
        ] {
            for row in 0..10 {
                assert_eq!(rewind_row_at(&phase, area(), 5, row), None);
            }
        }
    }

    #[test]
    fn set_cursor_moves_and_clamps() {
        let mut phase = RewindPhase::Picker {
            points: vec![point(0), point(1)],
            selected: 0,
            undo: false,
        };
        assert!(set_rewind_cursor(&mut phase, 1));
        assert!(!set_rewind_cursor(&mut phase, 1)); // no change
        // Clamp out-of-range to last point (already at last, so no change)
        assert!(!set_rewind_cursor(&mut phase, 99));
        if let RewindPhase::Picker { selected, .. } = phase {
            assert_eq!(selected, 1);
        } else {
            panic!("expected picker");
        }

        let mut confirm = RewindPhase::Confirm {
            target_prompt_index: 0,
            active_idx: 0,
            prompt_preview: None,
            shell_note: None,
        };
        set_rewind_cursor(&mut confirm, 2);
        if let RewindPhase::Confirm { active_idx, .. } = confirm {
            assert_eq!(active_idx, 2);
        } else {
            panic!("expected confirm");
        }
        set_rewind_cursor(&mut confirm, 99);
        if let RewindPhase::Confirm { active_idx, .. } = confirm {
            assert_eq!(active_idx, 4);
        } else {
            panic!("expected confirm");
        }
    }

    #[test]
    fn activate_matches_enter_semantics() {
        let picker = RewindPhase::Picker {
            points: vec![point(10), point(20)],
            selected: 1,
            undo: false,
        };
        assert!(matches!(
            rewind_activate(&picker),
            RewindInput::PickerSelect(20)
        ));

        let error = RewindPhase::Error {
            message: "x".into(),
        };
        assert!(matches!(rewind_activate(&error), RewindInput::DismissError));

        let confirm_go = RewindPhase::Confirm {
            target_prompt_index: 4,
            active_idx: 0,
            prompt_preview: None,
            shell_note: None,
        };
        assert!(matches!(
            rewind_activate(&confirm_go),
            RewindInput::Confirm(4)
        ));

        for (idx, scope) in [
            (1, RewindScope::ConversationOnly),
            (2, RewindScope::FilesOnly),
        ] {
            let phase = RewindPhase::Confirm {
                target_prompt_index: 4,
                active_idx: idx,
                prompt_preview: None,
                shell_note: None,
            };
            assert!(
                matches!(rewind_activate(&phase), RewindInput::ConfirmScoped(4, s) if s == scope),
                "row {idx}"
            );
        }

        let confirm_never = RewindPhase::Confirm {
            target_prompt_index: 4,
            active_idx: 3,
            prompt_preview: None,
            shell_note: None,
        };
        assert!(matches!(
            rewind_activate(&confirm_never),
            RewindInput::ConfirmNeverAsk(4)
        ));

        let confirm_no = RewindPhase::Confirm {
            target_prompt_index: 4,
            active_idx: 4,
            prompt_preview: None,
            shell_note: None,
        };
        assert!(matches!(
            rewind_activate(&confirm_no),
            RewindInput::Dismissed
        ));
    }

    #[test]
    fn confirm_letter_keys() {
        let state = confirm_state();
        assert!(matches!(
            handle_rewind_key(&state, &key(KeyCode::Char('y'))),
            RewindInput::Confirm(3)
        ));
        assert!(matches!(
            handle_rewind_key(&state, &key(KeyCode::Char('n'))),
            RewindInput::Dismissed
        ));
        assert!(matches!(
            handle_rewind_key(&state, &key(KeyCode::Char('a'))),
            RewindInput::ConfirmNeverAsk(3)
        ));
    }

    #[test]
    fn esc_dismisses_from_confirm() {
        let state = confirm_state();
        assert!(matches!(
            handle_rewind_key(&state, &key(KeyCode::Esc)),
            RewindInput::Dismissed
        ));
    }

    #[test]
    fn backspace_ignored_on_confirm() {
        let state = confirm_state();
        assert!(matches!(
            handle_rewind_key(&state, &key(KeyCode::Backspace)),
            RewindInput::Consumed
        ));
    }

    #[test]
    fn esc_dismisses_from_picker_and_other_phases() {
        let s = RewindState {
            phase: RewindPhase::Picker {
                points: vec![],
                selected: 0,
                undo: false,
            },
            anchor_entry_idx: 0,
            stashed_draft: None,
            selected_prompt_index: None,
        };
        assert!(matches!(
            handle_rewind_key(&s, &key(KeyCode::Esc)),
            RewindInput::Dismissed
        ));

        let s = RewindState::new_cancel_offer(0, None, None);
        assert!(matches!(
            handle_rewind_key(&s, &key(KeyCode::Esc)),
            RewindInput::Dismissed
        ));

        let s = RewindState {
            phase: RewindPhase::Loading,
            anchor_entry_idx: 0,
            stashed_draft: None,
            selected_prompt_index: None,
        };
        assert!(matches!(
            handle_rewind_key(&s, &key(KeyCode::Esc)),
            RewindInput::Dismissed
        ));
    }

    #[test]
    fn key_label_renders_special_sentinels() {
        assert_eq!(key_label('\x1b'), "Esc");
        assert_eq!(key_label('\x08'), "Bksp");
        assert_eq!(key_label('y'), "y");
        assert_eq!(key_label('a'), "a");
    }

    // ── F3 §3.6: shell changes in the picker and the confirm ─────────────

    #[test]
    fn f3_picker_row_counts_shell_changes_and_marks_unknown() {
        let mut p = point(1);
        assert_eq!(shell_row_label(&p), None);
        p.shell_files = 2;
        assert_eq!(shell_row_label(&p).as_deref(), Some("+2 shell changes"));
        p.shell_files = 1;
        assert_eq!(shell_row_label(&p).as_deref(), Some("+1 shell change"));
        p.shell_unknown = true;
        assert_eq!(
            shell_row_label(&p).as_deref(),
            Some("Shell changes unknown")
        );
    }

    #[test]
    fn f3_points_decode_shell_fields_from_the_wire() {
        let p: RewindPointInfo = serde_json::from_value(serde_json::json!({
            "prompt_index": 2, "shell_files": 3, "shell_unknown": true, "shell_note": "folder not trusted"
        }))
        .unwrap();
        assert_eq!((p.shell_files, p.shell_unknown), (3, true));
        assert_eq!(p.shell_note.as_deref(), Some("folder not trusted"));
        let r: RewindResponse = serde_json::from_value(serde_json::json!({
            "success": true, "target_prompt_index": 0,
            "not_restored": [{"path": "big.bin", "reason": "too large"}],
            "head_moved": {"from": "abc1234", "to": "def5678"}
        }))
        .unwrap();
        assert_eq!(r.not_restored[0].path, "big.bin");
        assert_eq!(r.head_moved.unwrap().to, "def5678");
    }

    #[test]
    fn f3_confirm_says_unsaved_shell_changes_stay() {
        let _theme = crate::theme::cache::pin_theme();
        let mut unknown = point(2);
        unknown.shell_unknown = true;
        unknown.shell_note = Some("not a git repository".into());
        let points = vec![point(0), point(1), unknown];
        assert_eq!(shell_unknown_note(&points[..2], 0), None);
        let note = shell_unknown_note(&points, 1).expect("turn 3 ran a command unsaved");
        assert!(
            note.contains("did not save (not a git repository)"),
            "{note}"
        );
        assert_eq!(
            shell_unknown_note(&points, 3),
            None,
            "turns before the target are kept"
        );
        let phase = RewindPhase::Confirm {
            target_prompt_index: 1,
            active_idx: 0,
            prompt_preview: None,
            shell_note: Some(note),
        };
        let h = rewind_overlay_height(&phase, 40);
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: h,
        };
        let mut buf = Buffer::empty(area);
        render_rewind_overlay(&mut buf, area, &phase, true);
        let text: String = (0..area.height)
            .flat_map(|y| (0..area.width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_string())
            .collect();
        assert!(text.contains("Those files stay as they are"), "{text}");
        assert!(text.contains("No"), "options still fit: {text}");
    }
}

#[cfg(test)]
mod tiny_buffer_tests {
    use super::*;

    fn phases() -> Vec<RewindPhase> {
        let conflicts: Vec<RewindConflictInfo> = (0..5)
            .map(|n| RewindConflictInfo {
                path: format!("src/some/long/path/file{n}.rs"),
                conflict_type: "modified_outside".into(),
            })
            .collect();
        vec![
            RewindPhase::Loading,
            RewindPhase::CancelOffer { active_idx: 0 },
            RewindPhase::Confirm {
                target_prompt_index: 0,
                active_idx: 0,
                prompt_preview: Some("fix the very long failing thing".into()),
                shell_note: None,
            },
            RewindPhase::Executing {
                target_prompt_index: 0,
            },
            RewindPhase::Previewing {
                target_prompt_index: 0,
                scope: RewindScope::All,
            },
            RewindPhase::Conflicts {
                target_prompt_index: 0,
                scope: RewindScope::All,
                overwrite: vec![false; conflicts.len()],
                active_idx: conflicts.len(),
                conflicts,
            },
            RewindPhase::Error {
                message: "something went wrong while rewinding".into(),
            },
            RewindPhase::UndoPreviewing,
            RewindPhase::Undoing,
            RewindPhase::UndoConfirm {
                response: RewindUndoResponse {
                    success: true,
                    available: true,
                    write_back: vec!["src/a.rs".into()],
                    skipped: vec![UndoSkip {
                        path: "notes.md".into(),
                        reason: String::new(),
                        copy: Some("notes.md.fuigo-undo-1".into()),
                    }],
                    error: None,
                },
            },
        ]
    }

    /// The overlay is sized for its content, but a short or shrinking terminal clamps the area to the buffer.
    /// Every row (title, options, notes, conflicts) must be clipped, never written outside it.
    #[test]
    fn rewind_overlay_renders_in_tiny_buffers_without_panic() {
        for phase in phases() {
            for (w, h) in [(20u16, 1u16), (20, 2), (20, 3), (20, 4)] {
                for focused in [true, false] {
                    let area = Rect::new(0, 0, w, h);
                    let mut buf = Buffer::empty(area);
                    render_rewind_overlay(&mut buf, area, &phase, focused);
                }
            }
        }
    }
}
