//! Conversation rewind dispatchers and prompt-entry lookup helpers.

use super::ctx::NO_SESSION_NOTICE;
use crate::app::actions::Effect;
use crate::app::agent::AgentId;
use crate::app::app_view::{ActiveView, AppView};
use crate::scrollback::block::RenderBlock;
use crate::scrollback::state::ScrollbackState;
use crate::views::prompt_widget::{PromptWidget, StashedPrompt};
use crate::views::rewind::{ConflictChoice, RewindPhase, RewindScope, RewindState};

/// User prompt that participates in the shell's prompt numbering.
/// Interjections render as user prompts but the shell never numbers them, so counting them would skew the positional prompt-to-entry mapping.
///
/// Known approximation: an interjection the shell converted into its own `interject-fallback-` turn IS shell-numbered.
/// Its live block (rendered from the interjection broadcast) is flagged `is_interjection` and carries no index.
/// The positional fallback thus under-counts around it until a resume replays it as an indexed prompt.
/// The primary path (explicit `prompt_index` matches) is unaffected.
fn is_indexed_user_prompt(block: &RenderBlock) -> bool {
    matches!(block, RenderBlock::UserPrompt(b) if !b.is_interjection)
}

fn stash_prompt(prompt: &mut PromptWidget) -> Option<StashedPrompt> {
    if prompt.text().is_empty() {
        None
    } else {
        Some(prompt.stash())
    }
}

pub(in crate::app) fn shell_prompt_index_at(
    scrollback: &ScrollbackState,
    entry_idx: usize,
) -> Option<usize> {
    for idx in (0..=entry_idx).rev() {
        if let Some(e) = scrollback.get(idx)
            && let RenderBlock::UserPrompt(ref block) = e.block
        {
            // A mid-turn interjection belongs to the enclosing turn; keep walking back to that turn's starting prompt
            if block.is_interjection {
                continue;
            }
            if let Some(pi) = block.prompt_index {
                return Some(pi);
            }
            let count = (0..=idx)
                .filter(|&i| {
                    scrollback
                        .get(i)
                        .is_some_and(|e2| is_indexed_user_prompt(&e2.block))
                })
                .count();
            return if count > 0 { Some(count - 1) } else { None };
        }
    }
    None
}

pub(in crate::app) fn find_user_prompt_entry_for_shell_index(
    scrollback: &ScrollbackState,
    target_prompt_index: usize,
) -> Option<usize> {
    for idx in (0..scrollback.len()).rev() {
        if let Some(entry) = scrollback.get(idx)
            && let RenderBlock::UserPrompt(ref block) = entry.block
            && block.prompt_index == Some(target_prompt_index)
        {
            return Some(idx);
        }
    }
    let mut count = 0usize;
    for idx in 0..scrollback.len() {
        if let Some(e) = scrollback.get(idx)
            && is_indexed_user_prompt(&e.block)
        {
            if count == target_prompt_index {
                return Some(idx);
            }
            count += 1;
        }
    }
    None
}

pub(super) fn dispatch_rewind(app: &mut AppView) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let Some(session_id) = agent.session.session_id.clone() else {
        app.show_toast(NO_SESSION_NOTICE);
        return vec![];
    };

    // Rewind takes input priority over the `/jump` picker; close a lingering one first so it can't reappear (stale) after rewind finishes
    agent.dismiss_jump_picker();

    let selected_idx = agent.scrollback.selected();
    let selected_shell_idx =
        selected_idx.and_then(|idx| shell_prompt_index_at(&agent.scrollback, idx));

    if agent.session.state.is_busy() {
        let anchor = agent.scrollback.len().saturating_sub(1);
        let draft = stash_prompt(&mut agent.prompt);
        agent.rewind_state = Some(RewindState::new_cancel_offer(
            anchor,
            draft,
            selected_shell_idx,
        ));
        return vec![];
    }

    let draft = stash_prompt(&mut agent.prompt);
    agent.rewind_state = Some(RewindState {
        phase: RewindPhase::Loading,
        anchor_entry_idx: selected_idx.unwrap_or(0),
        stashed_draft: draft,
        selected_prompt_index: selected_shell_idx,
    });

    vec![Effect::FetchRewindPoints {
        agent_id: id,
        session_id,
    }]
}

pub(super) fn dispatch_rewind_show_picker(app: &mut AppView) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let Some(session_id) = agent.session.session_id.clone() else {
        app.show_toast(NO_SESSION_NOTICE);
        return vec![];
    };

    // Rewind takes input priority over the `/jump` picker; close a lingering one first so it can't reappear (stale) after rewind finishes
    agent.dismiss_jump_picker();

    if agent.session.state.is_busy() {
        let anchor = agent.scrollback.len().saturating_sub(1);
        let draft = stash_prompt(&mut agent.prompt);
        agent.rewind_state = Some(RewindState::new_cancel_offer(anchor, draft, None));
        return vec![];
    }

    let draft = stash_prompt(&mut agent.prompt);
    agent.rewind_state = Some(RewindState {
        phase: RewindPhase::Loading,
        anchor_entry_idx: 0,
        stashed_draft: draft,
        selected_prompt_index: None,
    });

    vec![Effect::FetchRewindPoints {
        agent_id: id,
        session_id,
    }]
}

pub(super) fn dispatch_rewind_picker_select(app: &mut AppView, prompt_index: usize) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let confirm = app.current_ui.confirm_before_rewind_enabled();
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };

    let point = agent.rewind_points.as_ref().and_then(
        |pts: &Vec<crate::views::rewind::RewindPointInfo>| {
            pts.iter().find(|p| p.prompt_index == prompt_index)
        },
    );
    let preview = point.and_then(|p| p.prompt_preview.clone());
    let shell_note = agent
        .rewind_points
        .as_deref()
        .and_then(|pts| crate::views::rewind::shell_unknown_note(pts, prompt_index));

    let anchor = find_user_prompt_entry_for_shell_index(&agent.scrollback, prompt_index);
    if let Some(entry_idx) = anchor {
        agent.scrollback.set_selected(Some(entry_idx));
    }

    let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    begin_rewind(
        agent,
        id,
        prompt_index,
        anchor.unwrap_or(0),
        draft,
        preview,
        shell_note,
        confirm,
    )
}

pub(super) fn dispatch_rewind_cancel_offer(app: &mut AppView) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let Some(session_id) = agent.session.session_id.clone() else {
        return vec![];
    };

    let anchor = agent
        .rewind_state
        .as_ref()
        .map(|s| s.anchor_entry_idx)
        .unwrap_or(0);
    let selected = agent
        .rewind_state
        .as_ref()
        .and_then(|s| s.selected_prompt_index);
    let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    agent.rewind_state = Some(RewindState {
        phase: RewindPhase::Loading,
        anchor_entry_idx: anchor,
        stashed_draft: draft,
        selected_prompt_index: selected,
    });
    let mut effects = vec![Effect::CancelTurn {
        session_id: session_id.clone(),
        cancel_subagents: true,
        trigger: None,
        // The rewind picker owns history via `handle_rewind`; this pre-cancel must not also pop the in-flight prompt
        rewind_prompt_id: None,
    }];
    effects.push(Effect::FetchRewindPoints {
        agent_id: id,
        session_id,
    });
    effects
}

pub(super) fn dispatch_rewind_confirm(app: &mut AppView, target: usize) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let anchor = agent
        .rewind_state
        .as_ref()
        .map(|s| s.anchor_entry_idx)
        .unwrap_or(0);
    let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    enter_executing(agent, id, target, anchor, draft, RewindScope::All)
}

/// Confirm with an explicit scope ("conversation only" / "files only").
pub(super) fn dispatch_rewind_confirm_scoped(
    app: &mut AppView,
    target: usize,
    scope: RewindScope,
) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let anchor = agent
        .rewind_state
        .as_ref()
        .map(|s| s.anchor_entry_idx)
        .unwrap_or(0);
    let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    enter_executing(agent, id, target, anchor, draft, scope)
}

/// The user answered the "files changed outside Fuigo" prompt.
pub(super) fn dispatch_rewind_conflict(app: &mut AppView, choice: ConflictChoice) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let Some(RewindPhase::Conflicts {
        target_prompt_index,
        scope,
        conflicts,
        overwrite,
        ..
    }) = agent.rewind_state.as_ref().map(|s| s.phase.clone())
    else {
        return vec![];
    };
    let anchor = agent
        .rewind_state
        .as_ref()
        .map(|s| s.anchor_entry_idx)
        .unwrap_or(0);
    match choice {
        ConflictChoice::Cancel => dispatch_rewind_dismiss(app),
        ConflictChoice::RestoreKeepMarked | ConflictChoice::OverwriteAll => {
            let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
            let all = choice == ConflictChoice::OverwriteAll;
            let (approved, keep): (Vec<_>, Vec<_>) = conflicts
                .into_iter()
                .enumerate()
                .partition(|(i, _)| all || overwrite.get(*i).copied().unwrap_or(false));
            start_forced(
                agent,
                id,
                target_prompt_index,
                anchor,
                draft,
                scope,
                approved.into_iter().map(|(_, c)| c.path).collect(),
                keep.into_iter().map(|(_, c)| c.path).collect(),
            )
        }
        ConflictChoice::KeepFiles => {
            let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
            start_forced(
                agent,
                id,
                target_prompt_index,
                anchor,
                draft,
                RewindScope::ConversationOnly,
                vec![],
                vec![],
            )
        }
    }
}

/// "Yes, and don't ask again": quiet-persist confirm-before-rewind off, then execute.
/// No settings checkmark toast; success/toast comes from the rewind itself.
pub(super) fn dispatch_rewind_confirm_never_ask(app: &mut AppView, target: usize) -> Vec<Effect> {
    let mut effects = Vec::new();
    let prev = app.current_ui.confirm_before_rewind_enabled();
    if prev {
        super::settings::setters::set_confirm_before_rewind_inner(app, false);
        super::settings::ui::refresh_open_settings_modals(app);
        effects.push(Effect::PersistSetting {
            key: "confirm_before_rewind",
            value: crate::settings::SettingValue::Bool(false),
            rollback_value: crate::settings::SettingValue::Bool(true),
        });
    }
    effects.extend(dispatch_rewind_confirm(app, target));
    effects
}

pub(super) fn dispatch_rewind_dismiss(app: &mut AppView) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    if let Some(d) = draft {
        agent.prompt.restore(d);
    }
    agent.rewind_points = None;
    vec![]
}

pub(super) fn dispatch_rewind_dismiss_error(app: &mut AppView) -> Vec<Effect> {
    dispatch_rewind_dismiss(app)
}

/// Enter `Executing` and emit `RewindExecute` (shared by confirm Yes and immediate execute when confirm-before-rewind is off).
fn enter_executing(
    agent: &mut crate::app::agent_view::AgentView,
    agent_id: AgentId,
    target: usize,
    anchor: usize,
    draft: Option<StashedPrompt>,
    scope: RewindScope,
) -> Vec<Effect> {
    // A conversation-only rewind touches no file, so there is nothing to preview. Anything that restores files
    // is a dry run first: the engine lists the files and any that were changed outside Fuigo (never overwritten unasked).
    if scope == RewindScope::ConversationOnly {
        return start_forced(
            agent,
            agent_id,
            target,
            anchor,
            draft,
            scope,
            vec![],
            vec![],
        );
    }
    let Some(session_id) = agent.session.session_id.clone() else {
        if let Some(d) = draft {
            agent.prompt.restore(d);
        }
        agent.rewind_state = None;
        agent.rewind_points = None;
        return vec![];
    };
    agent.rewind_state = Some(RewindState {
        phase: RewindPhase::Previewing {
            target_prompt_index: target,
            scope,
        },
        anchor_entry_idx: anchor,
        stashed_draft: draft,
        selected_prompt_index: None,
    });
    vec![Effect::RewindExecute {
        agent_id,
        session_id,
        target_prompt_index: target,
        mode: scope,
        force: false,
        approved: vec![],
        keep: vec![],
    }]
}

/// Execute for real (`force: true`), overwriting only the conflicts in `approved` (the ones the user chose to overwrite;
/// none after a clean preview) and leaving those in `keep`, so a file changed since the preview stops the rewind.
#[allow(clippy::too_many_arguments)]
fn start_forced(
    agent: &mut crate::app::agent_view::AgentView,
    agent_id: AgentId,
    target: usize,
    anchor: usize,
    draft: Option<StashedPrompt>,
    scope: RewindScope,
    approved: Vec<String>,
    keep: Vec<String>,
) -> Vec<Effect> {
    let Some(session_id) = agent.session.session_id.clone() else {
        if let Some(d) = draft {
            agent.prompt.restore(d);
        }
        agent.rewind_state = None;
        agent.rewind_points = None;
        return vec![];
    };
    agent.rewind_state = Some(RewindState {
        phase: RewindPhase::Executing {
            target_prompt_index: target,
        },
        anchor_entry_idx: anchor,
        stashed_draft: draft,
        selected_prompt_index: None,
    });
    vec![Effect::RewindExecute {
        agent_id,
        session_id,
        target_prompt_index: target,
        mode: scope,
        force: true,
        approved,
        keep,
    }]
}

/// When `confirm` is true, open the confirm dialog for any target; otherwise execute immediately.
fn begin_rewind(
    agent: &mut crate::app::agent_view::AgentView,
    agent_id: AgentId,
    target: usize,
    anchor: usize,
    draft: Option<StashedPrompt>,
    prompt_preview: Option<String>,
    shell_note: Option<String>,
    confirm: bool,
) -> Vec<Effect> {
    if confirm {
        agent.rewind_state = Some(RewindState {
            phase: RewindPhase::Confirm {
                target_prompt_index: target,
                active_idx: 0,
                prompt_preview,
                shell_note,
            },
            anchor_entry_idx: anchor,
            stashed_draft: draft,
            selected_prompt_index: Some(target),
        });
        return vec![];
    }
    enter_executing(agent, agent_id, target, anchor, draft, RewindScope::All)
}

/// One line saying what a finished rewind did, from the engine's own `reverted_files`.
pub(crate) fn rewind_result_message(response: &crate::views::rewind::RewindResponse) -> String {
    let n = response.reverted_files.len();
    let files_only = response.mode.as_deref() == Some("files_only");
    let conversation_only = response.mode.as_deref() == Some("conversation_only");
    let file_word = if n == 1 { "file" } else { "files" };
    match (files_only, conversation_only, n) {
        (true, _, 0) => "No tracked file changes to restore".to_string(),
        (true, _, n) => format!("Restored {n} {file_word}"),
        (_, true, _) | (_, _, 0) => "Reverted conversation".to_string(),
        (_, _, n) => format!("Reverted conversation and {n} {file_word}"),
    }
}

/// `msg` plus the restored paths, one per line (capped so a huge rewind cannot flood the transcript).
fn restored_files_block(msg: &str, files: &[String]) -> String {
    const MAX: usize = 20;
    let mut out = msg.to_string();
    for f in files.iter().take(MAX) {
        out.push_str("\n  ");
        out.push_str(f);
    }
    if files.len() > MAX {
        out.push_str(&format!("\n  and {} more", files.len() - MAX));
    }
    out
}

/// The result block: restored paths, deleted paths, then what stays as it is, then a moved HEAD (F3 §3.6), and last
/// the undo key when the rewind saved copies first.
pub(crate) fn rewind_result_block(
    msg: &str,
    response: &crate::views::rewind::RewindResponse,
) -> String {
    const MAX: usize = 20;
    let restored: Vec<String> = response
        .reverted_files
        .iter()
        .filter(|f| !response.deleted_files.contains(f))
        .cloned()
        .collect();
    let mut out = restored_files_block(msg, &restored);
    if !response.deleted_files.is_empty() {
        out.push_str(&restored_files_block("\nDeleted:", &response.deleted_files));
    }
    if !response.not_restored.is_empty() {
        out.push_str("\nNot restored:");
        for f in response.not_restored.iter().take(MAX) {
            out.push_str(&format!("\n  {} ({})", f.path, f.reason));
        }
        if response.not_restored.len() > MAX {
            out.push_str(&format!(
                "\n  and {} more",
                response.not_restored.len() - MAX
            ));
        }
    }
    if !response.unchecked.is_empty() {
        out.push_str("\nIdentity not checked (restored as before):");
        for f in response.unchecked.iter().take(MAX) {
            out.push_str("\n  ");
            out.push_str(f);
        }
        if response.unchecked.len() > MAX {
            out.push_str(&format!("\n  and {} more", response.unchecked.len() - MAX));
        }
    }
    if let Some(head) = &response.head_moved {
        out.push_str(&format!(
            "\nA command in these turns moved HEAD from {} to {}. Fuigo restored files only; HEAD and the index were not changed.",
            head.from, head.to
        ));
    }
    if !response.no_undo.is_empty() {
        out.push_str(&restored_files_block(
            "\nRestored without a saved copy (undo cannot bring these back):",
            &response.no_undo,
        ));
    }
    if response.undo_available {
        out.push_str("\nUndo with `u` in /rewind. The conversation stays rewound.");
    }
    out
}

/// The result needs the transcript, not a toast: files changed, or something stays as it is.
fn result_needs_block(response: &crate::views::rewind::RewindResponse) -> bool {
    !response.reverted_files.is_empty()
        || !response.deleted_files.is_empty()
        || !response.not_restored.is_empty()
        || response.head_moved.is_some()
        || response.undo_available
}

pub(super) fn dispatch_rewind_success(
    app: &mut AppView,
    agent_id: crate::app::agent::AgentId,
    response: crate::views::rewind::RewindResponse,
) -> Vec<Effect> {
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };

    if let Some(RewindPhase::Previewing {
        target_prompt_index,
        scope,
    }) = agent.rewind_state.as_ref().map(|s| s.phase.clone())
    {
        let anchor = agent
            .rewind_state
            .as_ref()
            .map(|s| s.anchor_entry_idx)
            .unwrap_or(0);
        let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
        if !response.conflicts.is_empty() {
            agent.rewind_state = Some(RewindState {
                phase: RewindPhase::Conflicts {
                    target_prompt_index,
                    scope,
                    overwrite: vec![false; response.conflicts.len()],
                    // On the first option, "restore the rest, keep the marked files": every file starts as keep.
                    active_idx: response.conflicts.len(),
                    conflicts: response.conflicts,
                },
                anchor_entry_idx: anchor,
                stashed_draft: draft,
                selected_prompt_index: Some(target_prompt_index),
            });
            return vec![];
        }
        if let Some(err) = response.error {
            // A refusal (damaged history, unreadable snapshots): nothing changed.
            agent.rewind_state = Some(RewindState {
                phase: RewindPhase::Error { message: err },
                anchor_entry_idx: anchor,
                stashed_draft: draft,
                selected_prompt_index: None,
            });
            return vec![];
        }
        return start_forced(
            agent,
            agent_id,
            target_prompt_index,
            anchor,
            draft,
            scope,
            vec![],
            vec![],
        );
    }

    if !response.success {
        let err = response.error.unwrap_or_else(|| "unknown error".into());
        let anchor = agent
            .rewind_state
            .as_ref()
            .map(|s| s.anchor_entry_idx)
            .unwrap_or(0);
        let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
        agent.rewind_state = Some(RewindState {
            phase: RewindPhase::Error { message: err },
            anchor_entry_idx: anchor,
            stashed_draft: draft,
            selected_prompt_index: None,
        });
        return vec![];
    }

    let target = response.target_prompt_index;
    let stashed_draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    let msg = rewind_result_message(&response);
    if response.mode.as_deref() == Some("files_only") {
        // Files only: the conversation and the prompt box stay exactly as they were.
        if let Some(draft) = stashed_draft {
            agent.prompt.restore(draft);
        }
        if app.screen_mode.is_minimal() || result_needs_block(&response) {
            agent
                .scrollback
                .push_block(RenderBlock::system(rewind_result_block(&msg, &response)));
        } else {
            agent.show_toast(&msg);
        }
        agent.set_active_pane(crate::app::agent_view::ActivePane::Prompt, false);
        agent.rewind_points = None;
        return vec![];
    }

    // The summary describes turns the rewind just removed (the shell clears its persisted copy on the same branch)
    // Bump gen so a late SessionMetaFromDisk hydrate cannot restore the pre-rewind summary.json value into the cleared field
    agent.set_last_turn_summary(None);
    // The footer's context usage follows the shortened conversation instead of keeping the pre-rewind value
    if let Some(used) = response.context_tokens {
        let total = agent.session.models.get_context_window().unwrap_or(0);
        agent.apply_context_used(used, total);
    }
    let target_idx = find_user_prompt_entry_for_shell_index(&agent.scrollback, target);
    // The images the rewound prompt carried: recorded when it was sent in this run, else rebuilt from the stored session on resume
    let target_entry = target_idx.and_then(|idx| agent.scrollback.get(idx));
    let target_block = target_entry.and_then(|entry| match &entry.block {
        RenderBlock::UserPrompt(ub) => Some(ub),
        _ => None,
    });
    let sent = target_entry.and_then(|entry| {
        agent
            .sent_prompt_attachments
            .get(&entry.id)
            .cloned()
            .or_else(|| {
                target_block
                    .filter(|ub| !ub.resumed_images.is_empty())
                    .map(|ub| crate::app::agent_view::SentPromptAttachments {
                        text: ub.text.clone().into(),
                        images: ub.resumed_images.clone(),
                        chip_elements: Vec::new(),
                        sent_image_numbers: ub.sent_image_numbers.clone(),
                    })
            })
    });
    // A sent image whose bytes are gone cannot be re-attached: say so rather than leave a silent `[Image #N]`
    let missing: Vec<String> = target_block
        .filter(|_| response.prompt_text.is_some())
        .map(|ub| {
            ub.sent_image_numbers
                .iter()
                .filter(|n| {
                    !sent
                        .as_ref()
                        .is_some_and(|s| s.images.iter().any(|img| img.display_number == **n))
                })
                .map(|n| format!("#{n}"))
                .collect()
        })
        .unwrap_or_default();
    let msg = match missing.len() {
        0 => msg,
        1 => format!(
            "{msg} · Image {} is no longer available and was not re-attached",
            missing[0]
        ),
        _ => format!(
            "{msg} · Images {} are no longer available and were not re-attached",
            missing.join(", ")
        ),
    };
    if let Some(anchor_idx) = target_idx {
        let removed = agent.scrollback.remove_from(anchor_idx);
        // Explicit drop BEFORE the purge: the rewound tail must be freed for the release below to return its pages
        // (Entries and their render caches are potentially most of a long transcript.)
        drop(removed);
        crate::memory_release::release_retained_memory("rewind-truncate");
    }

    if app.screen_mode.is_minimal() || result_needs_block(&response) {
        // Minimal has no toast area and can't erase committed lines, so the confirmation stays in scrollback there.
        // The restored files are listed in scrollback in every mode, so the user can see exactly what changed.
        agent
            .scrollback
            .push_block(RenderBlock::system(rewind_result_block(&msg, &response)));
    } else {
        agent.show_toast(&msg);
    }

    if let Some(ref prompt_text) = response.prompt_text {
        agent.prompt.set_text_discarding_images(prompt_text);
        if let Some(sent) = sent {
            // Chip ranges fit only the text they were taken on; the images re-chip by their `[Image #N]` text either way
            if sent.text.text == *prompt_text {
                agent.prompt.restore_chip_elements(&sent.chip_elements);
            }
            agent.prompt.set_images(sent.images);
        }
    } else if let Some(draft) = stashed_draft {
        agent.prompt.restore(draft);
    }

    agent.set_active_pane(crate::app::agent_view::ActivePane::Prompt, false);

    agent.rewind_points = None;
    agent.scrollback.goto_bottom();

    vec![]
}

// TaskResult handlers.

pub(super) fn handle_rewind_points_loaded(
    app: &mut AppView,
    agent_id: AgentId,
    points: Vec<crate::views::rewind::RewindPointInfo>,
    undo_available: bool,
) -> Vec<Effect> {
    let confirm = app.current_ui.confirm_before_rewind_enabled();
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    // Only the request /rewind is still waiting for: after Esc, a late reply must not reopen the picker.
    if !matches!(
        agent.rewind_state.as_ref().map(|s| &s.phase),
        Some(RewindPhase::Loading)
    ) {
        return vec![];
    }
    agent.rewind_points = Some(points.clone());

    let desired_target = agent
        .rewind_state
        .as_ref()
        .and_then(|s| s.selected_prompt_index);
    let stashed = agent.rewind_state.take().and_then(|s| s.stashed_draft);

    // With an undo record the picker opens even with no turn left, so `u` can be reached.
    if points.is_empty() && !undo_available {
        if let Some(stashed) = stashed {
            agent.prompt.restore(stashed);
        }
        app.show_toast("No undoable prompts");
        return vec![];
    }

    if let Some(dt) = desired_target {
        let resolved = points
            .iter()
            .find(|p| p.prompt_index == dt)
            .or_else(|| points.iter().max_by_key(|p| p.prompt_index))
            .cloned();

        if let Some(point) = resolved {
            let target = point.prompt_index;
            let preview = point.prompt_preview.clone();
            let shell_note = crate::views::rewind::shell_unknown_note(&points, target);
            let anchor = find_user_prompt_entry_for_shell_index(&agent.scrollback, target);
            let draft = stashed.or_else(|| stash_prompt(&mut agent.prompt));
            if let Some(entry_idx) = anchor {
                agent.scrollback.set_selected(Some(entry_idx));
            }
            return begin_rewind(
                agent,
                agent_id,
                target,
                anchor.unwrap_or(0),
                draft,
                preview,
                shell_note,
                confirm,
            );
        }
    }

    let mut sorted = points;
    sorted.sort_by(|a, b| b.prompt_index.cmp(&a.prompt_index));
    let draft = stashed.or_else(|| stash_prompt(&mut agent.prompt));
    let initial_anchor = sorted
        .first()
        .map(|p| {
            find_user_prompt_entry_for_shell_index(&agent.scrollback, p.prompt_index).unwrap_or(0)
        })
        .unwrap_or(0);
    agent.rewind_state = Some(RewindState {
        phase: RewindPhase::Picker {
            points: sorted,
            selected: 0,
            undo: undo_available,
        },
        anchor_entry_idx: initial_anchor,
        stashed_draft: draft,
        selected_prompt_index: None,
    });
    agent.scrollback.scroll_to_entry_center(initial_anchor);
    vec![]
}

pub(super) fn handle_rewind_execute_failed(
    app: &mut AppView,
    agent_id: AgentId,
    error: String,
) -> Vec<Effect> {
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    let anchor = agent
        .rewind_state
        .as_ref()
        .map(|s| s.anchor_entry_idx)
        .unwrap_or(0);
    let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    agent.rewind_state = Some(RewindState {
        phase: RewindPhase::Error { message: error },
        anchor_entry_idx: anchor,
        stashed_draft: draft,
        selected_prompt_index: None,
    });
    vec![]
}

/// `u` in the picker (`run: false`): ask what an undo would do; Enter on that list (`run: true`) runs it.
pub(super) fn dispatch_rewind_undo(app: &mut AppView, run: bool) -> Vec<Effect> {
    let ActiveView::Agent(id) = app.active_view else {
        return vec![];
    };
    let Some(agent) = app.agents.get_mut(&id) else {
        return vec![];
    };
    let Some(session_id) = agent.session.session_id.clone() else {
        return dispatch_rewind_dismiss(app);
    };
    let Some(state) = agent.rewind_state.as_mut() else {
        return vec![];
    };
    state.phase = if run {
        RewindPhase::Undoing
    } else {
        RewindPhase::UndoPreviewing
    };
    vec![Effect::RewindUndo {
        agent_id: id,
        session_id,
        run,
    }]
}

/// The undo's answer: a preview shows its list (nothing has changed yet); a run reports what it wrote and closes.
pub(super) fn handle_rewind_undo_complete(
    app: &mut AppView,
    agent_id: AgentId,
    run: bool,
    response: crate::views::rewind::RewindUndoResponse,
) -> Vec<Effect> {
    let Some(agent) = app.agents.get_mut(&agent_id) else {
        return vec![];
    };
    let Some(state) = agent.rewind_state.as_mut() else {
        return vec![];
    };
    if !run {
        state.phase = RewindPhase::UndoConfirm { response };
        return vec![];
    }
    if !response.success {
        state.phase = RewindPhase::Error {
            message: response
                .error
                .unwrap_or_else(|| "the undo did not run".to_string()),
        };
        return vec![];
    }
    agent
        .scrollback
        .push_block(RenderBlock::system(undo_result_block(&response)));
    let draft = agent.rewind_state.take().and_then(|s| s.stashed_draft);
    if let Some(d) = draft {
        agent.prompt.restore(d);
    }
    agent.rewind_points = None;
    agent.set_active_pane(crate::app::agent_view::ActivePane::Prompt, false);
    agent.scrollback.goto_bottom();
    vec![]
}

/// What a finished undo wrote back and what it left, with where each saved copy went.
pub(crate) fn undo_result_block(response: &crate::views::rewind::RewindUndoResponse) -> String {
    let n = response.write_back.len();
    let mut out = restored_files_block(
        &format!(
            "Undid the last rewind: wrote back {n} {}. The conversation stays rewound.",
            if n == 1 { "file" } else { "files" }
        ),
        &response.write_back,
    );
    if !response.skipped.is_empty() {
        out.push_str("\nLeft as they are:");
        for s in response.skipped.iter().take(20) {
            match &s.copy {
                Some(copy) => {
                    out.push_str(&format!("\n  {} (saved copy written as {copy})", s.path))
                }
                None => out.push_str(&format!("\n  {} ({})", s.path, s.reason)),
            }
        }
        if response.skipped.len() > 20 {
            out.push_str(&format!("\n  and {} more", response.skipped.len() - 20));
        }
    }
    if let Some(note) = &response.error {
        out.push_str(&format!("\n{note}"));
    }
    out
}
