use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use super::lines::{diff, record};
use crate::app::agent_view::{AgentView, CardId};
use crate::app::app_view::{AppView, AuthMode, AuthState, SessionPickerEntry, TrustState};
use crate::app::consent::{ConsentSegment, ConsentState};
use crate::scrollback::block::{BlockContent, RenderBlock};
use crate::views::modal::ActiveModal;
use crate::views::picker::PickerState;
use crate::views::session_picker::{PickerItem, build_entry_map, effective_filter_query};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Card {
    pub id: CardId,
    pub incarnation: u64,
    pub text: String,
    pub rows: Vec<(usize, String, String)>,
    evidence: u64,
}

pub(super) fn card(agent: &AgentView) -> Option<Card> {
    describe_card(agent, 8192)
}

pub(super) fn describe_card(agent: &AgentView, diff_limit: usize) -> Option<Card> {
    let id = agent.front_card()?;
    let mut text = String::new();
    let mut rows = Vec::new();
    let mut incarnation = 0;
    let mut evidence = DefaultHasher::new();
    record(
        &mut text,
        "Waiting for your answer.",
        &format!(
            "{} in {}",
            crate::views::session_title::entry_title(agent),
            agent.session.cwd.display()
        ),
    );
    match &id {
        CardId::Permission(_) => {
            use agent_client_protocol::ToolCallContent;
            use fuigo_tty_utils::escape_unsafe_display;
            let permission = agent.permission_queue.front()?;
            record(&mut text, "Permission", &permission.title);
            if let Some(label) = &permission.subagent_label {
                record(&mut text, "Requester", &escape_unsafe_display(label));
            }
            if let Some(command) = &permission.bash_command_raw {
                record(&mut text, "Command", &escape_unsafe_display(command));
            }
            for detail in permission
                .description
                .iter()
                .chain(permission.auto_review.iter())
            {
                record(&mut text, "Detail", detail);
            }
            let tool = &permission.request.request.tool_call;
            let sid = permission.request.request.session_id.0.as_ref();
            let owner = agent.subagent_views.get(sid).map_or(agent, Box::as_ref);
            let edit = owner
                .session
                .tracker
                .pending_tool_entry_id(tool.tool_call_id.0.as_ref())
                .and_then(|id| owner.scrollback.get_by_id(id))
                .and_then(|entry| match &entry.block {
                    RenderBlock::ToolCall(
                        crate::scrollback::blocks::tool::ToolCallBlock::Edit(edit),
                    ) if !edit.hunks.is_empty() => Some(edit),
                    _ => None,
                });
            if let Some(edit) = edit {
                record(&mut text, "Proposed changes", &edit.path);
                for line in edit.hunks.iter().flatten() {
                    (&line.text, line.lo, line.ln, line.tag as u8).hash(&mut evidence);
                }
                diff(&mut text, &edit.hunks, diff_limit);
            } else {
                for content in tool.fields.content.as_deref().unwrap_or_default() {
                    if let ToolCallContent::Diff(change) = content {
                        change.path.hash(&mut evidence);
                        change.old_text.hash(&mut evidence);
                        change.new_text.hash(&mut evidence);
                        record(
                            &mut text,
                            "Proposed changes",
                            &change.path.to_string_lossy(),
                        );
                        let hunks = fuigo_pager_diff::diff_hunks_from_strings(
                            change.old_text.as_deref().unwrap_or_default(),
                            &change.new_text,
                            1,
                        );
                        diff(&mut text, &hunks, diff_limit);
                    }
                }
            }
            let pattern = agent
                .permission_pattern_edit
                .as_ref()
                .map(|edit| edit.buffer.as_str());
            for (i, option) in permission.options.iter().enumerate() {
                if let Some((row, _)) = permission.row_text(i, pattern) {
                    let prefix = if i == permission.active_idx {
                        "Selected option"
                    } else {
                        "Option"
                    };
                    record(
                        &mut text,
                        prefix,
                        &format!("{} {}", i + 1, escape_unsafe_display(&row)),
                    );
                    rows.push((i, row, option.option_id.0.to_string()));
                }
            }
            record(
                &mut text,
                "Focus",
                match permission.focus {
                    crate::views::permission_view::PermissionFocus::Options => "Options",
                    crate::views::permission_view::PermissionFocus::FollowupInput => {
                        "Follow-up message"
                    }
                    crate::views::permission_view::PermissionFocus::PatternEdit => "Edit rule",
                },
            );
            if permission.focus == crate::views::permission_view::PermissionFocus::FollowupInput {
                record(&mut text, "Draft", agent.prompt.text());
            }
            record(
                &mut text,
                "Keys",
                "Up and Down choose. Enter acts on the selected row. Escape goes back.",
            );
        }
        CardId::Question(..) => {
            let question = agent.question_view.as_ref()?;
            let active = question.questions.get(question.active_tab)?;
            record(
                &mut text,
                "Question",
                &format!(
                    "{} of {}. {}",
                    question.active_tab + 1,
                    question.questions.len(),
                    active.question
                ),
            );
            let selected = question.selected_labels(question.active_tab);
            for (i, option) in active.options.iter().enumerate() {
                let key = crate::views::question_view::option_shortcut_label(i)
                    .map_or(String::new(), |key| format!("Key {key}. "));
                record(
                    &mut text,
                    if i == question.cursor() {
                        "Focused option"
                    } else {
                        "Option"
                    },
                    &format!(
                        "{}. {key}{}. {}{}",
                        i + 1,
                        option.label,
                        option.description,
                        if selected.contains(&option.label) {
                            " Selected."
                        } else {
                            ""
                        }
                    ),
                );
                rows.push((
                    i,
                    option.label.clone(),
                    option.id.clone().unwrap_or_default(),
                ));
            }
            if question.focus == crate::views::question_view::QuestionFocus::InputMode {
                record(&mut text, "Custom answer", agent.prompt.text());
            }
            if let Some(preview) = question.focused_preview() {
                record(&mut text, "Preview", preview);
            }
            if !question.no_freeform {
                record(
                    &mut text,
                    "Custom answer",
                    if question.is_on_freeform_row() {
                        "Focused"
                    } else {
                        "Available"
                    },
                );
                if let Some(draft) = question.per_question_freeform.get(question.active_tab) {
                    record(&mut text, "Draft", draft);
                }
            }
            if let Some(index) = question.bottom_panel_index {
                record(
                    &mut text,
                    "Selected",
                    if index == 0 {
                        "Chat about this"
                    } else {
                        "Skip interview"
                    },
                );
            }
            record(
                &mut text,
                "Keys",
                "Up and Down choose. Left and Right change the question. Enter confirms. Escape goes back.",
            );
        }
        CardId::Plan(_) => {
            let plan = agent.plan_approval_view.as_ref()?;
            incarnation = plan.reader_id;
            use crate::views::plan_approval_view::{PlanApprovalFocus, PlanReviewSource};
            let file = (plan.source == PlanReviewSource::FileBacked)
                .then(|| agent.plan_file_path())
                .flatten();
            let live = file.as_ref().and_then(|path| {
                record(&mut text, "Plan file", &path.to_string_lossy());
                match std::fs::read_to_string(path) {
                    Ok(body) => Some(body),
                    Err(error) => {
                        record(
                            &mut text,
                            "Notice",
                            &format!("Could not read the plan file. {error}"),
                        );
                        None
                    }
                }
            });
            let body = live
                .as_deref()
                .or(plan.plan_content.as_deref())
                .unwrap_or("No plan written");
            body.hash(&mut evidence);
            record(&mut text, "Plan", body);
            for comment in &plan.comments {
                record(
                    &mut text,
                    "Comment",
                    &format!(
                        "Lines {} through {}. {}",
                        comment.line_range.start, comment.line_range.end, comment.text
                    ),
                );
            }
            record(
                &mut text,
                "Plan focus",
                match plan.focus {
                    PlanApprovalFocus::Preview => "Preview",
                    PlanApprovalFocus::Prompt => "Revision notes",
                    PlanApprovalFocus::Commenting => "Line comment",
                },
            );
            let draft = agent.prompt.text();
            if !draft.is_empty() || plan.focus != PlanApprovalFocus::Preview {
                draft.hash(&mut evidence);
                record(&mut text, "Draft", draft);
            }
            let keys = match plan.focus {
                PlanApprovalFocus::Preview
                    if agent
                        .line_viewer
                        .as_ref()
                        .is_some_and(|viewer| viewer.list_state.input_mode().is_some()) =>
                {
                    "Enter finishes the input. Escape cancels it."
                }
                PlanApprovalFocus::Preview
                    if plan.shortcuts_armed && agent.line_viewer.is_some() =>
                {
                    "A approves. T implements in a new tab. Q abandons the plan. Enter adds a line comment. Tab opens revision notes."
                }
                PlanApprovalFocus::Preview if agent.line_viewer.is_some() => {
                    "Move or press Tab to activate the plan controls. Typing starts revision notes."
                }
                PlanApprovalFocus::Preview => "Tab opens revision notes.",
                PlanApprovalFocus::Prompt
                    if plan.shortcuts_armed
                        && !plan.note_started
                        && agent.prompt.text_without_image_chips().trim().is_empty()
                        && !agent.prompt.file_search_visible() =>
                {
                    "A approves. Enter sends revision notes. Tab returns to the plan."
                }
                PlanApprovalFocus::Prompt => "Enter sends revision notes. Tab returns to the plan.",
                PlanApprovalFocus::Commenting => "Enter saves the line comment. Escape cancels it.",
            };
            record(&mut text, "Keys", keys);
        }
        CardId::CancelTurn => {
            let cancel = agent.cancel_turn_view.as_ref()?;
            incarnation = agent.cancel_turn_reader_id;
            record(
                &mut text,
                "Cancel turn",
                &format!("{} running", cancel.running_count),
            );
            for (i, choice) in crate::views::modal::CancelTurnChoice::ALL
                .iter()
                .enumerate()
            {
                record(
                    &mut text,
                    if i == cancel.active_idx {
                        "Selected option"
                    } else {
                        "Option"
                    },
                    &format!("{} {}", i + 1, choice.label()),
                );
            }
            record(&mut text, "Keys", "Enter chooses. Escape keeps running.");
        }
        CardId::McpElicitation(_) => {
            use crate::views::elicitation_view::{
                ElicitationActionFocus, ElicitationFocus, FieldValueUi,
            };
            use fuigo_tools::mcp_elicitation::ElicitFieldKind;
            let elicit = agent.elicitation_view.as_ref()?;
            incarnation = elicit.reader_id;
            record(&mut text, "Server question", &elicit.title());
            record(&mut text, "Question", &elicit.message);
            if let Some(url) = elicit.url() {
                record(
                    &mut text,
                    "Destination",
                    &fuigo_tty_utils::escape_unsafe_display(url),
                );
            }
            if let Some(form) = elicit.form() {
                for (i, field) in form.fields.iter().enumerate() {
                    let focused =
                        i == form.field_cursor && elicit.focus != ElicitationFocus::Actions;
                    let requirement = if field.spec.required {
                        "required"
                    } else {
                        "optional"
                    };
                    record(
                        &mut text,
                        if focused { "Focused field" } else { "Field" },
                        &format!(
                            "{} of {}. {}. {requirement}. {}",
                            i + 1,
                            form.fields.len(),
                            field.spec.title,
                            field.spec.description.as_deref().unwrap_or_default()
                        ),
                    );
                    match &field.value {
                        FieldValueUi::Text { draft } => record(&mut text, "Value", draft),
                        FieldValueUi::Toggle { on } => {
                            record(&mut text, "Value", if *on { "Yes" } else { "No" })
                        }
                        _ => {}
                    }
                    if let ElicitFieldKind::SingleSelect { options, .. }
                    | ElicitFieldKind::MultiSelect { options, .. } = &field.spec.kind
                    {
                        for (j, option) in options.iter().enumerate() {
                            let selected = match &field.value {
                                FieldValueUi::Choice { index } => *index == Some(j),
                                _ => field.option_selected(j),
                            };
                            let cursor = focused
                                && elicit.focus == ElicitationFocus::Editing
                                && field.is_multi_select()
                                && field.option_cursor() == j;
                            record(
                                &mut text,
                                if cursor { "Focused option" } else { "Option" },
                                &format!(
                                    "{} of {}. {}. {}",
                                    j + 1,
                                    options.len(),
                                    option.label,
                                    if selected { "Selected" } else { "Unselected" },
                                ),
                            );
                            rows.push((j, field.spec.name.clone(), option.value.clone()));
                        }
                    }
                    if let Some(error) = &field.error {
                        record(&mut text, "Error", error);
                    }
                }
            }
            if let Some(error) = elicit.banner_error() {
                record(&mut text, "Error", error);
            }
            let enter = if elicit.is_url_waiting() {
                "Waiting for browser. Enter closes. O opens the link again."
            } else {
                match (
                    elicit.focus,
                    elicit.current_field().map(|field| &field.value),
                ) {
                    (ElicitationFocus::Actions, _) => match elicit.action_focus {
                        ElicitationActionFocus::Accept => {
                            "Accept selected. Enter accepts. N declines."
                        }
                        ElicitationActionFocus::Decline => {
                            "Decline selected. Enter declines. Y accepts."
                        }
                    },
                    (ElicitationFocus::Editing, Some(FieldValueUi::Multi { .. })) => {
                        "Space toggles the focused option. Enter closes the option list."
                    }
                    (ElicitationFocus::Editing, _) => "Enter ends text editing.",
                    (_, Some(FieldValueUi::Choice { .. })) => "Enter selects the next option.",
                    (_, Some(FieldValueUi::Toggle { .. })) => "Enter toggles the value.",
                    (_, Some(FieldValueUi::Multi { .. })) => "Enter opens the options.",
                    (_, Some(FieldValueUi::Text { .. })) => "Enter edits this field.",
                    _ => "Tab moves to the actions.",
                }
            };
            record(&mut text, "Keys", enter);
        }
    }
    Some(Card {
        id,
        incarnation,
        text,
        rows,
        evidence: evidence.finish(),
    })
}

pub(super) fn agent(app: &AppView) -> Option<&AgentView> {
    let root = app.active_agent()?;
    Some(
        root.active_subagent
            .as_ref()
            .and_then(|sid| root.subagent_views.get(sid).map(Box::as_ref))
            .unwrap_or(root),
    )
}

pub(super) fn agent_mut(app: &mut AppView) -> Option<&mut AgentView> {
    let root = app.agents.get_mut(&app.active_view.agent_id()?)?;
    if let Some(child) = root.active_subagent.as_ref()
        && root.subagent_views.contains_key(child)
    {
        return root.subagent_views.get_mut(child).map(Box::as_mut);
    }
    Some(root)
}

fn row(title: &str, name: &str, index: usize, total: usize, leave: &str) -> String {
    format!(
        "{title}. {name}. {} of {total}. {leave}.",
        if total == 0 { 0 } else { index + 1 }
    )
}

pub(super) fn transcript(agent: &AgentView) -> (String, usize, usize) {
    let sb = &agent.scrollback;
    let indices = sb.visible_entry_range().filter(|&i| {
        !sb.is_entry_hidden(i) && sb.entry(i).is_some_and(|entry| entry.block.is_selectable())
    });
    let selected = sb.selected().and_then(|i| sb.entry(i));
    let index = indices
        .clone()
        .position(|i| Some(i) == sb.selected())
        .unwrap_or(usize::MAX);
    let summary = selected.map_or_else(
        || "No row selected".into(),
        |entry| {
            let detail = entry
                .block
                .copy_meta()
                .or_else(|| entry.block.searchable_text())
                .unwrap_or_default();
            let enter = if agent.highlighted_link_target().is_some() {
                "Enter opens the highlighted link"
            } else if matches!(&entry.block, RenderBlock::Subagent(child)
            if agent.subagent_views.contains_key(&child.child_session_id))
            {
                "Enter opens the sub-agent"
            } else if entry.block.has_normal_fullscreen_viewer() {
                "Enter opens the entry viewer"
            } else if !entry.block.video_references().is_empty() {
                "Enter plays the video"
            } else if !entry.block.image_references().is_empty() {
                "Enter opens the image when supported"
            } else {
                "F7 reviews this entry"
            };
            format!(
                "{}. {enter}",
                detail
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or_default()
            )
        },
    );
    (summary, index, indices.count())
}

pub(super) fn agents(state: &crate::views::agents_modal::AgentsModalState) -> String {
    use crate::views::agents_modal::{AgentsTab, PersonaConfirmAction};
    if let Some(PersonaConfirmAction::Delete { name, path }) = &state.persona_confirm {
        return format!(
            "Delete persona {name} at {}? Y deletes. N or Escape cancels.",
            path.display()
        );
    }
    if let Some(input) = &state.persona_input {
        return format!(
            "Create persona. Field {:?}. Name {}. Description {}. Instructions {}. Scope {}. Enter creates the file in {}.",
            input.active_field(),
            input.name(),
            input.description(),
            input.instructions(),
            input.scope().label(),
            state.cwd.display(),
        );
    }
    let (label, selected, rows, enter) = match state.active_tab {
        AgentsTab::Agents => {
            let item = state.agents.get(state.selected);
            let label = item.map_or("No agents".into(), |entry| {
                format!(
                    "{}. {}. {}. T changes availability. S changes the default",
                    entry.name,
                    entry.description,
                    if entry.enabled { "Enabled" } else { "Disabled" },
                )
            });
            let enter = if item
                .is_some_and(|e| e.source_path.is_some() || e.definition.prompt_body.is_some())
            {
                "Enter opens the definition"
            } else {
                "No definition to open"
            };
            (label, state.selected, state.filtered_indices(), enter)
        }
        AgentsTab::Personas => (
            state
                .personas
                .get(state.persona_selected)
                .map_or("No personas".into(), |p| p.name.clone()),
            state.persona_selected,
            state.filtered_persona_indices(),
            "Enter opens persona details",
        ),
    };
    let enter = if state.search_active {
        "Enter finishes filtering"
    } else {
        enter
    };
    row(
        state.active_tab.label(),
        &format!("{label}. Filter {}. {enter}", state.search_query()),
        rows.iter().position(|&i| i == selected).unwrap_or(0),
        rows.len(),
        "Escape goes back",
    )
}

pub(super) fn dock(agent: &AgentView) -> (String, usize, usize) {
    use crate::views::dock::{DockItem, Section};
    let items = agent.dock_items();
    let row = match items.get(agent.dock_cursor) {
        Some(DockItem::Header(section)) => format!("{section:?}. Enter expands or collapses"),
        Some(DockItem::RevealRemaining(section)) => {
            format!("{section:?}. Enter reveals the remaining rows")
        }
        Some(DockItem::Row(section, i)) => {
            let item = match section {
                Section::Workflows => agent
                    .dock_workflow_rows()
                    .into_iter()
                    .nth(*i)
                    .map(|(_, row)| row),
                Section::Subagents => agent
                    .dock_subagent_rows()
                    .into_iter()
                    .nth(*i)
                    .map(|(_, _, row)| row),
                Section::Tasks => agent
                    .dock_task_rows()
                    .into_iter()
                    .nth(*i)
                    .map(|(_, row)| row),
                Section::Watchers => agent
                    .dock_watcher_rows()
                    .into_iter()
                    .nth(*i)
                    .map(|(_, row)| row),
                Section::Queued => None,
            };
            item.map_or_else(
                || format!("{section:?}"),
                |row| {
                    format!(
                        "{}. {}. {}",
                        row.kind,
                        row.description,
                        if row.openable { "Enter opens" } else { "" }
                    )
                },
            )
        }
        None => "No dock row selected".into(),
    };
    (row, agent.dock_cursor, items.len())
}

pub(super) fn btw_text(side: &crate::views::btw_overlay::BtwOverlayState) -> String {
    use crate::views::btw_overlay::BtwOverlayState;
    match side {
        BtwOverlayState::Loading { .. } => "Waiting for a side answer.".into(),
        BtwOverlayState::Done { content, .. } => content.text(),
        BtwOverlayState::Error { error, .. } => format!("Side question failed. {error}"),
    }
}

pub(super) fn composer(agent: &AgentView) -> String {
    use crate::app::agent_view::{PromptInputMode, PromptMode};
    if agent.prompt.any_dropdown_open() {
        return prompt(&agent.prompt);
    }
    if matches!(agent.prompt_mode, PromptMode::EditingQueued { .. }) {
        return "Editing queued message. Enter saves the edit.".into();
    }
    let (mode, action) = match agent.prompt_input_mode {
        PromptInputMode::Normal => ("Prompt", "sends the message"),
        PromptInputMode::Bash => ("Bash prompt", "runs the shell command"),
        PromptInputMode::Remember => ("Remember prompt", "submits the memory note"),
    };
    if agent.multiline_mode && agent.prompt_input_mode != PromptInputMode::Bash {
        format!("{mode}. Multiline. Enter inserts a newline. Shift+Enter {action}.")
    } else {
        format!("{mode}. Enter {action}.")
    }
}

pub(super) fn prompt(prompt: &crate::views::prompt_widget::PromptWidget) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    if prompt.file_search_visible() {
        let file = prompt
            .file_search
            .selected_result()
            .map(|result| result.path.to_string())
            .unwrap_or("Searching".into());
        return row(
            "Files",
            &file,
            prompt.file_search.selected(),
            prompt.file_search.results().topk.len(),
            "Escape closes",
        );
    }
    if prompt.history_search.is_active() {
        return row(
            "Prompt history",
            prompt
                .history_search
                .selected_text()
                .unwrap_or("No matching prompts"),
            prompt.history_search.selected,
            prompt.history_search.result_count(),
            "Escape closes",
        );
    }
    let slash = prompt.slash_state.snapshot();
    if slash.open {
        let label = slash
            .selection()
            .map(|item| format!("{}. {}", item.display, item.description))
            .unwrap_or_default();
        return format!(
            "Slash commands. {}. {} of {}. Up and Down choose. Escape closes.",
            label,
            slash.selected + 1,
            slash.matches.len()
        );
    }
    let text = prompt.text();
    let caret = prompt.cursor().min(text.len());
    let prefix = text.get(..caret).unwrap_or_default();
    let suffix = text.get(caret..).unwrap_or_default();
    let before = prefix.rsplit('\n').next().unwrap_or_default();
    let after = suffix.split('\n').next().unwrap_or_default();
    let character = after.graphemes(true).next().unwrap_or("end of line");
    format!(
        "Line {}, column {}. At {}. {}{}. {} images.",
        prefix.bytes().filter(|c| *c == b'\n').count() + 1,
        before.graphemes(true).count() + 1,
        character,
        before,
        after,
        prompt.images.len()
    )
}

fn picker(title: &str, state: &PickerState, selected: &str, total: usize) -> String {
    format!(
        "{} Filter {}. Up and Down choose. Enter opens.",
        row(title, selected, state.selected, total, "Escape goes back"),
        state.query()
    )
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SessionRow {
    pub generation: u64,
    pub confirming_delete: bool,
    pub index: Option<usize>,
    pub id: String,
    pub text: String,
}

pub(super) fn session_row(app: &AppView) -> Option<SessionRow> {
    let agent = agent(app);
    let modal = agent
        .and_then(|a| a.active_modal.as_ref())
        .or(app.welcome_doc_viewer.as_ref());
    let (state, entries, query, hits, grouped, loading, source, cwd, pending, generation) =
        match modal {
            Some(ActiveModal::SessionPicker {
                state,
                entries,
                entries_query,
                content_results,
                content_loading,
                source_filter,
                pending_delete,
                generation,
                ..
            }) => (
                state,
                entries.as_deref(),
                entries_query.as_deref(),
                content_results.as_deref(),
                true,
                *content_loading,
                *source_filter,
                agent.map_or(app.cwd.as_path(), |a| a.session.cwd.as_path()),
                pending_delete.as_ref(),
                *generation,
            ),
            None if matches!(app.active_view, super::super::app_view::ActiveView::Welcome)
                && (app.session_picker_entries.is_some() || app.session_picker_loading)
                && matches!(app.auth_state, AuthState::Done)
                && matches!(app.trust_state, TrustState::Done)
                && matches!(app.consent_state, ConsentState::Done) =>
            {
                (
                    &app.session_picker_state,
                    app.session_picker_entries.as_deref(),
                    app.session_picker_entries_query.as_deref(),
                    app.session_picker_content_results.as_deref(),
                    app.session_picker_grouped,
                    app.session_picker_content_loading,
                    app.session_picker_source_filter,
                    app.cwd.as_path(),
                    app.session_picker_pending_delete.as_ref(),
                    app.session_picker_generation,
                )
            }
            _ => return None,
        };
    let repo = crate::views::session_picker::repo_name_from_cwd(&cwd.to_string_lossy());
    let map = build_entry_map(
        entries,
        hits,
        effective_filter_query(state.query(), query),
        grouped,
        loading,
        source,
        Some(&repo),
    );
    let disabled: Vec<_> = map.iter().map(Option::is_none).collect();
    let cursor = crate::views::picker::first_selectable_index(state.selected, map.len(), &disabled);
    let selected = match map.get(cursor).and_then(Option::as_ref) {
        Some(PickerItem::Fuzzy { original_index }) => entries
            .and_then(|es| es.get(*original_index))
            .map(|entry: &SessionPickerEntry| {
                (
                    format!(
                        "{} in {}. {}. {}",
                        entry.summary, entry.cwd, entry.source, entry.updated_at
                    ),
                    format!("{}:{}", entry.source, entry.id),
                )
            }),
        Some(PickerItem::Content { hit_index }) => {
            hits.and_then(|hits| hits.get(*hit_index)).map(|hit| {
                (
                    format!(
                        "{} in {}. {}",
                        hit.summary,
                        hit.cwd,
                        hit.snippet.as_deref().unwrap_or_default()
                    ),
                    format!("local:{}", hit.session_id),
                )
            })
        }
        None => None,
    };
    let index = selected.as_ref().map(|_| cursor);
    let (label, id) = selected.unwrap_or(("No session selected".into(), String::new()));
    let mut text = row(
        "Resume session",
        &label,
        map.iter().take(cursor).flatten().count(),
        map.iter().flatten().count(),
        "Escape goes back",
    );
    text.push_str(&format!(
        " Source {}. Filter {}. Enter resumes. D asks to delete.",
        source.label(),
        state.query()
    ));
    if let Some(sid) = crate::views::session_picker::session_id_for_direct_load(state.query())
        && index.is_none()
    {
        text.push_str(&format!(" Enter loads session {sid}."));
    }
    if index.is_some() {
        text.push_str(" Control W resumes in a new worktree when available.");
    }
    if let Some(target) = pending {
        text.push_str(&format!(
            " Delete session {} in {}? Y deletes. N cancels.",
            target.session_id, target.cwd
        ));
    }
    Some(SessionRow {
        generation,
        confirming_delete: pending.is_some(),
        index,
        id,
        text,
    })
}

pub(super) fn modal(modal: &ActiveModal, agent: Option<&AgentView>) -> String {
    let title = modal.message(false);
    match modal {
        ActiveModal::CommandPalette { entries, state, .. } => {
            let filtered = agent.map(|agent| {
                crate::views::modal::filter_palette_entries(
                    state.query(),
                    agent.sharing_enabled,
                    &agent.prompt.slash_controller,
                )
            });
            let entries = filtered.as_deref().unwrap_or(entries);
            let name = entries
                .get(state.selected)
                .map(|item| format!("{}. {}", item.label, item.shortcut))
                .unwrap_or_else(|| "No commands".into());
            picker(title, state, &name, entries.len())
        }
        ActiveModal::ArgPicker { items, state, .. } => {
            let label = items
                .get(state.selected)
                .map(|row| format!("{}. {}", row.display, row.description))
                .unwrap_or("No results".into());
            picker(title, state, &label, items.len())
        }
        ActiveModal::DocPicker { entries, state, .. } => {
            let entries = crate::views::modal::filter_doc_entries(entries, state.query());
            let name = entries
                .get(state.selected)
                .map(|(_, item)| format!("{}. {}", item.title, item.description))
                .unwrap_or_else(|| "No guides".into());
            picker(title, state, &name, entries.len())
        }
        ActiveModal::Settings { state } => state.reader_focus(),
        ActiveModal::ResetSettingsConfirm { .. } => format!(
            "{}. Y resets. N or Escape cancels.",
            crate::views::modal::reset_confirm_prompt(modal).unwrap_or_else(|| title.into())
        ),
        ActiveModal::DocViewer {
            content, scroll, ..
        } => row(
            title,
            content.lines().nth(*scroll as usize).unwrap_or(""),
            *scroll as usize,
            content.lines().count(),
            "Escape goes back",
        ),
        ActiveModal::RememberNoteReview {
            raw_content,
            enhanced_content,
            showing_enhanced,
            scroll,
            cwd,
            ..
        } => {
            let (version, content) = match enhanced_content.as_deref() {
                Some(enhanced) if *showing_enhanced => ("Enhanced", enhanced),
                _ => ("Original", raw_content.as_str()),
            };
            let count = content.lines().count();
            let index = (*scroll as usize).min(count.saturating_sub(1));
            let selected = content.lines().nth(index).unwrap_or_default();
            format!(
                "{}\n{content}",
                row(
                    title,
                    &format!("{version} note in {}. {selected}", cwd.display()),
                    index,
                    count,
                    "Enter saves this version. Escape cancels"
                ),
            )
        }
        ActiveModal::FolderTrust { state } => {
            use crate::views::trust_modal::{Confirm, TABS, confirm_text};
            let snap = &state.snapshot;
            let folder = snap.key.as_ref().unwrap_or(&snap.cwd);
            let (label, index, total) = if state.tab() == 0 {
                (
                    format!(
                        "{}. {} T offers trust, U offers to stop trusting",
                        folder.display(),
                        snap.status.line()
                    ),
                    0,
                    1,
                )
            } else {
                let label =
                    snap.rows
                        .get(state.selected)
                        .map_or("No trusted folders".into(), |entry| {
                            let scope = if entry.settings_only {
                                "Settings only"
                            } else {
                                "Settings and shell commands"
                            };
                            format!(
                                "{}. {scope}. U offers to stop trusting",
                                entry.folder.display()
                            )
                        });
                (label, state.selected, snap.rows.len())
            };
            let mut text = row(
                TABS[state.tab()],
                &label,
                index,
                total,
                "Tab switches lists. Escape goes back",
            );
            if let Some(confirm) = &state.confirm {
                let target = match confirm {
                    Confirm::RevokeOther(path) => path,
                    _ => folder,
                };
                text.push_str(&format!(" {} {}", target.display(), confirm_text(confirm)));
            }
            text
        }
        ActiveModal::MemoryBrowser { state } => {
            if let Some(review) = &state.review {
                return review.reader_focus();
            }
            let rows = state
                .filtered_indices()
                .iter()
                .filter(|&&i| !state.entries[i].is_header);
            format!(
                "{} Filter {}. R reviews suggestions.",
                row(
                    title,
                    &state.selected_entry().map_or_else(
                        || "No file selected".to_owned(),
                        |entry| entry.path.display().to_string()
                    ),
                    rows.clone()
                        .take_while(
                            |&&i| Some(i) != state.filtered_indices().get(state.selected).copied()
                        )
                        .count(),
                    rows.count(),
                    "Escape goes back",
                ),
                state.query()
            )
        }
        ActiveModal::ShortcutsHelp {
            entries,
            state,
            filter_active,
            collapsed_sections,
            ..
        } => {
            use crate::views::shortcuts_help::{entry_display, filter_entries};
            let filtered =
                filter_entries(entries, state.query(), *filter_active, collapsed_sections);
            let label = filtered
                .get(state.selected)
                .map(|&i| {
                    let (name, detail) = entry_display(entries, i);
                    format!("{name}. {detail}")
                })
                .unwrap_or_default();
            picker(title, state, &label, filtered.len())
        }
        ActiveModal::UsageInfo { state } => row(
            title,
            state.active_tab.label(),
            state.active_tab.index(),
            crate::views::usage_modal::UsageInfoTab::ALL.len(),
            "Tab switches sections. Escape goes back",
        ),
        ActiveModal::SessionPicker { .. } | ActiveModal::EditConfirm { .. } => {
            row(title, "", 0, 0, "Escape goes back")
        }
    }
}

pub(super) fn rewind(phase: &crate::views::rewind::RewindPhase) -> String {
    use crate::views::rewind::{RewindPhase::*, conflict_options, shell_row_label, undo_lines};
    match phase {
        Picker {
            points,
            selected,
            undo,
        } => {
            let name = points.get(*selected).map_or_else(
                || "No rewind point".to_owned(),
                |point| {
                    format!(
                        "Turn {}. {}. {}",
                        point.prompt_index + 1,
                        point.prompt_preview.as_deref().unwrap_or("No preview"),
                        shell_row_label(point).unwrap_or_default()
                    )
                },
            );
            row(
                "Rewind",
                &name,
                *selected,
                points.len(),
                if *undo {
                    "Enter chooses this point. U previews undo. Escape goes back"
                } else {
                    "Enter chooses this point. Escape goes back"
                },
            )
        }
        Confirm {
            target_prompt_index,
            active_idx,
            prompt_preview,
            shell_note,
        } => {
            let choices = [
                "Y rewinds conversation and files",
                "C rewinds conversation only",
                "F rewinds files only",
                "A rewinds and stops asking",
                "N cancels",
            ];
            format!(
                "{}\n{}\n{}",
                row(
                    &format!(
                        "Rewind to turn {}? {}",
                        target_prompt_index + 1,
                        prompt_preview.as_deref().unwrap_or_default()
                    ),
                    choices[*active_idx],
                    *active_idx,
                    choices.len(),
                    "Enter chooses this option"
                ),
                choices.join(". "),
                shell_note.as_deref().unwrap_or_default()
            )
        }
        Conflicts {
            target_prompt_index,
            scope,
            conflicts,
            overwrite,
            active_idx,
        } => {
            let mut choices: Vec<_> = conflicts
                .iter()
                .zip(overwrite)
                .map(|(file, overwrite)| {
                    format!(
                        "{}. {}.",
                        file.path,
                        if *overwrite { "Overwrite" } else { "Keep" }
                    )
                })
                .collect();
            choices.extend(
                conflict_options(*scope, conflicts.len())
                    .into_iter()
                    .map(|(key, label, _)| format!("{key}: {label}")),
            );
            format!(
                "{}\n{}",
                row(
                    &format!(
                        "Rewind to turn {}. File conflicts. Scope {}",
                        target_prompt_index + 1,
                        scope.wire()
                    ),
                    choices
                        .get(*active_idx)
                        .map(String::as_str)
                        .unwrap_or_default(),
                    *active_idx,
                    choices.len(),
                    "Enter acts on this row. Escape cancels",
                ),
                choices.join("\n")
            )
        }
        CancelOffer { active_idx } => row(
            "A turn is running. Y stops it and opens rewind. N lets it finish",
            if *active_idx == 0 {
                "Stop and rewind"
            } else {
                "Let it finish"
            },
            *active_idx,
            2,
            "Enter chooses this option",
        ),
        UndoConfirm { response } => undo_lines(response)
            .into_iter()
            .map(|(text, _)| text)
            .collect::<Vec<_>>()
            .join("\n"),
        Error { message } => format!("Rewind failed. {message}. Enter goes back."),
        Loading => "Loading rewind points.".into(),
        Previewing { .. } | UndoPreviewing => "Checking files.".into(),
        Executing { .. } => "Rewinding.".into(),
        Undoing => "Undoing rewind.".into(),
    }
}

pub(super) fn welcome(app: &AppView) -> (String, bool, bool) {
    let mut text = String::new();
    let mut trust = false;
    let mut consent = false;
    match &app.auth_state {
        AuthState::Authenticating { auth_url, mode, .. } => {
            let line = match mode {
                AuthMode::ApiKey => "Enter API key. Input hidden.",
                AuthMode::Loopback => "Open link, then paste the sign-in value. Input hidden.",
                AuthMode::Device => "Follow the device sign-in instructions.",
                _ => "Signing in. Escape cancels.",
            };
            record(&mut text, "Sign in", line);
            if let Some(url) = auth_url {
                record(&mut text, "Sign-in link", url);
            }
        }
        AuthState::Done if !app.picker_modal && app.has_access() && !app.is_zdr_blocked() => {
            if let ConsentState::Pending { notice, .. } = &app.consent_state {
                consent = true;
                record(&mut text, "Consent", &notice.title);
                for part in &notice.segments {
                    match part {
                        ConsentSegment::Text(body) => record(&mut text, "Consent", body),
                        ConsentSegment::Link { index, label } => record(
                            &mut text,
                            "Consent link",
                            &format!(
                                "{} {} {}",
                                index + 1,
                                label,
                                notice
                                    .links
                                    .get(*index)
                                    .map(String::as_str)
                                    .unwrap_or_default()
                            ),
                        ),
                    }
                }
                record(
                    &mut text,
                    "Choices",
                    &format!("A: {}. Q quits.", notice.accept_label),
                );
            } else if let TrustState::Pending {
                workspace, upgrade, ..
            } = &app.trust_state
            {
                trust = true;
                record(&mut text, "Folder trust", &workspace.to_string_lossy());
                if *upgrade {
                    record(
                        &mut text,
                        "Folder trust",
                        "This folder was previously trusted for settings only.",
                    );
                }
                record(
                    &mut text,
                    "Choices",
                    "Y or Enter trusts project settings, hooks and tools. N continues without trusting. Q quits.",
                );
            } else {
                let mut input = prompt(&app.welcome_prompt);
                if !app.welcome_prompt.any_dropdown_open() {
                    input.push_str(" Enter sends.");
                }
                record(&mut text, "Welcome", &input);
            }
        }
        _ => {
            if app.is_zdr_blocked() {
                record(
                    &mut text,
                    "Access",
                    "Account access is blocked by the current privacy policy.",
                );
            }
            if let AuthState::Pending { error: Some(error) } = &app.auth_state {
                record(&mut text, "Error", error);
            }
            let entries = crate::app::pending_menu::menu_entries_for(
                &app.sign_in_menu_status(),
                app.picker_modal,
                app.picker_page,
                &app.models,
                app.pick_make_default,
            );
            let rows: Vec<_> = entries.iter().map(|entry| entry.row).collect();
            for (i, entry) in entries.iter().enumerate() {
                let key = crate::app::pending_menu::row_shortcut(&rows, i);
                record(
                    &mut text,
                    if Some(i) == app.welcome_menu_index {
                        "Selected sign-in option"
                    } else {
                        "Sign-in option"
                    },
                    &format!("{key} {}", entry.label),
                );
            }
        }
    }
    (text, trust, consent)
}
