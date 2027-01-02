mod focus;
mod lines;

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::actions::ActionId;
use crate::app::agent_view::{CARD_REACTION_TIME, CardId, KeyOwner};
use crate::app::app_view::{ActiveView, AppView, InputOutcome};
use crate::app::consent::ConsentLegibility;
use crate::render::draw::TermWriter;
use crate::scrollback::block::RenderBlock;
use crate::scrollback::entry::EntryId;
use crate::scrollback::state::ScrollbackState;
use crate::views::agent::ActivePane;
use crate::views::modal::ActiveModal;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

pub(crate) use lines::record;
pub(crate) use lines::{Delta, Transcript};

static CARD_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_card_id() -> u64 {
    CARD_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn tool_status(sb: &ScrollbackState, out: &mut String, id: EntryId, finished: bool) {
    let Some(entry) = sb.get_by_id(id) else {
        return;
    };
    let RenderBlock::ToolCall(tool) = &entry.block else {
        return;
    };
    let name = lines::tool_name(tool);
    if finished {
        record(
            out,
            "Tool finished",
            &format!(
                "{name}. {}",
                if tool.is_success() {
                    "Completed"
                } else {
                    "Failed"
                }
            ),
        );
        lines::describe(out, &entry.block, false);
    } else {
        record(
            out,
            "Tool started",
            &format!("{name} {}", entry.block.copy_meta().unwrap_or_default()),
        );
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Focus {
    view: (ActiveView, Option<String>),
    binding: Option<(u32, u64)>,
    card: Option<focus::Card>,
    peer: Option<(String, bool)>,
    picker: Option<focus::SessionRow>,
    text: String,
    trust: bool,
    consent: bool,
    modal: Option<std::mem::Discriminant<ActiveModal>>,
    modal_target: Option<String>,
    rewind: Option<std::mem::Discriminant<crate::views::rewind::RewindPhase>>,
    agents: bool,
}

impl Focus {
    fn current(app: &AppView) -> Self {
        let agent = focus::agent(app);
        let mut current = Self {
            view: app.focus_signature(),
            binding: agent.map(|a| (a.session_binding_epoch, a.load_attempt)),
            card: None,
            peer: None,
            picker: None,
            text: String::new(),
            trust: false,
            consent: false,
            modal: None,
            modal_target: None,
            rewind: None,
            agents: false,
        };
        if let Some(picker) = focus::session_row(app) {
            record(&mut current.text, "Focus", &picker.text);
            current.picker = Some(picker);
        } else if let Some(modal) = agent.and_then(|a| a.active_modal.as_ref()).or_else(|| {
            matches!(app.active_view, ActiveView::Welcome)
                .then_some(app.welcome_doc_viewer.as_ref())
                .flatten()
        }) {
            current.modal = Some(std::mem::discriminant(modal));
            current.modal_target = match modal {
                ActiveModal::FolderTrust { state } => {
                    Some(format!("{} {:?}", state.request_id, state.confirm))
                }
                ActiveModal::RememberNoteReview { rewrite_nonce, .. } => {
                    Some(rewrite_nonce.to_string())
                }
                ActiveModal::MemoryBrowser { state } => {
                    state.review.as_ref().and_then(|r| r.reader_target())
                }
                _ => None,
            };
            record(&mut current.text, "Focus", &focus::modal(modal, agent));
        } else if let Some(agent) = agent {
            if let Some(dialog) = agent.peer.dialog() {
                let key = (dialog.message_id().to_owned(), dialog.is_expired());
                current.peer = Some(key);
            } else if let Some(card) = focus::card(agent) {
                current.card = Some(card);
                if matches!(agent.key_owner(), KeyOwner::Pane) {
                    record(
                        &mut current.text,
                        "Focus",
                        "Card parked. Tab returns to the question.",
                    );
                }
            } else if let Some(rewind) = &agent.rewind_state {
                current.rewind = Some(std::mem::discriminant(&rewind.phase));
                record(&mut current.text, "Focus", &focus::rewind(&rewind.phase));
            } else {
                let name = crate::views::session_title::entry_title(agent);
                let title = format!("{name} in {}", agent.session.cwd.display());
                let (pane, selected, index, total, leave) = match agent.active_pane {
                    ActivePane::Prompt => ("Prompt", focus::composer(agent), 0, 0, ""),
                    ActivePane::Queue => {
                        let ids = agent.queue.entry_ids();
                        let selected_id = agent.queue.selected_id();
                        let index = ids
                            .iter()
                            .position(|id| Some(*id) == selected_id)
                            .unwrap_or(0);
                        (
                            "Queue",
                            agent
                                .queue
                                .selected_text()
                                .unwrap_or("No queued message")
                                .into(),
                            index,
                            ids.len(),
                            "Escape goes back",
                        )
                    }
                    ActivePane::Scrollback => {
                        let (summary, index, total) = focus::transcript(agent);
                        ("Transcript", summary, index, total, "F7 reviews text")
                    }
                    ActivePane::Todo => pane_row("To-do list", agent.todo.reader_row()),
                    ActivePane::Tasks => pane_row("Tasks", agent.tasks.reader_row()),
                    ActivePane::Catalog => pane_row("Agent catalog", agent.catalog.reader_row()),
                    ActivePane::Btw => (
                        "Side answer",
                        agent.active_btw_state().map_or_else(
                            || "No side answer".into(),
                            |side| side.question().to_owned(),
                        ),
                        agent.active_btw_tab,
                        agent.btw_tabs.len(),
                        "F6 reads the answer. Left and Right switch tabs. Escape closes",
                    ),
                    ActivePane::Dock => {
                        let (summary, index, total) = focus::dock(agent);
                        ("Dock", summary, index, total, "Escape goes back")
                    }
                };
                let status = if agent.session.loading_replay {
                    "Loading history"
                } else if agent.session.state.is_cancelling() {
                    "Stopping"
                } else if agent.session.state.is_busy() {
                    "Working"
                } else {
                    "Ready"
                };
                if let Some(extensions) = &agent.extensions_modal {
                    let i = extensions.picker_state.selected;
                    let name = extensions
                        .entry_labels_cache
                        .get(i)
                        .map(String::as_str)
                        .unwrap_or_default();
                    record(
                        &mut current.text,
                        "Focus",
                        &format!(
                            "Extensions. {name}. {} of {}. Escape closes.",
                            i + 1,
                            extensions.entry_labels_cache.len()
                        ),
                    );
                } else if let Some(viewer) = &agent.line_viewer {
                    let (row, _, total) = viewer.list_state.reader_row(&viewer.lines);
                    let i = viewer.list_state.selected_index().map_or(0, |i| i + 1);
                    record(
                        &mut current.text,
                        "Focus",
                        &format!(
                            "File viewer. {}. {row}. {i} of {total}. Escape closes.",
                            viewer.path.display()
                        ),
                    );
                } else if let Some(viewer) = &agent.block_viewer {
                    let (row, index, total) = viewer.reader_row();
                    record(
                        &mut current.text,
                        "Focus",
                        &format!(
                            "Block viewer. {row}. {} of {total}. Escape closes.",
                            index + 1
                        ),
                    );
                } else if let Some(agents) = &agent.agents_modal {
                    current.agents = true;
                    record(&mut current.text, "Focus", &focus::agents(agents));
                } else if let Some(jump) = &agent.jump_state {
                    let label = jump
                        .entries
                        .get(jump.selected)
                        .map_or("No turn selected", |entry| &entry.preview);
                    let index = jump
                        .entries
                        .get(jump.selected)
                        .map_or(0, |_| jump.selected + 1);
                    record(
                        &mut current.text,
                        "Focus",
                        &format!(
                            "Jump to turn. {label}. {index} of {}. Enter jumps. Escape goes back.",
                            jump.entries.len(),
                        ),
                    );
                } else if let Some(image) = &agent.image_viewer {
                    let name = image.title.as_deref().unwrap_or("Image");
                    record(
                        &mut current.text,
                        "Focus",
                        &format!(
                            "Image viewer. {name}. {}. 1 of 1. Escape closes.",
                            image.mime_type,
                        ),
                    );
                } else if let Some(video) = &agent.video_viewer {
                    let name = video.title.as_deref().unwrap_or("Video");
                    record(
                        &mut current.text,
                        "Focus",
                        &format!("Video viewer. {name}. 1 of 1. Escape closes.",),
                    );
                } else if agent.gboom.is_some() || agent.stoke.is_some() {
                    record(
                        &mut current.text,
                        "Focus",
                        "Game. Escape closes. Use /fullscreen for visual play.",
                    );
                } else if pane == "Prompt" {
                    record(
                        &mut current.text,
                        "Focus",
                        &format!("{title}. {status}. {selected}"),
                    );
                } else {
                    record(
                        &mut current.text,
                        "Focus",
                        &format!(
                            "{title}. {status}. {pane}. {selected}. {} of {total}. {leave}.",
                            if total == 0 || index == usize::MAX {
                                0
                            } else {
                                index + 1
                            }
                        ),
                    );
                }
            }
        } else if let Some(dashboard) = &app.dashboard
            && matches!(app.active_view, ActiveView::AgentDashboard)
        {
            let rows = dashboard.rows(
                &app.agents,
                app.dashboard_roster(),
                app.workspace_dashboard_enabled,
                app.workspace_snapshot.as_ref(),
            );
            let found = rows
                .iter()
                .enumerate()
                .find(|(_, row)| Some(&row.id) == dashboard.selected.as_ref());
            let (i, label) = found
                .map(|(i, row)| (i + 1, row.label.as_str()))
                .unwrap_or((0, ""));
            record(
                &mut current.text,
                "Focus",
                &format!(
                    "Dashboard. {label}. {i} of {}. Escape goes back.",
                    rows.len()
                ),
            );
        } else {
            (current.text, current.trust, current.consent) = focus::welcome(app);
        }
        current
    }

    fn same_question(&self, other: &Self) -> bool {
        self.view == other.view
            && self.binding == other.binding
            && self.card.as_ref().map(|c| (&c.id, c.incarnation))
                == other.card.as_ref().map(|c| (&c.id, c.incarnation))
            && self
                .picker
                .as_ref()
                .map(|p| (p.generation, p.confirming_delete))
                == other
                    .picker
                    .as_ref()
                    .map(|p| (p.generation, p.confirming_delete))
            && self.modal == other.modal
            && self.modal_target == other.modal_target
            && self.trust == other.trust
            && self.consent == other.consent
            && self.rewind == other.rewind
            && self.agents == other.agents
            && self.peer == other.peer
    }

    fn actionable(&self) -> bool {
        self.card.is_some()
            || self.peer.is_some()
            || self.picker.is_some()
            || self.trust
            || self.consent
            || self.modal.is_some()
            || self.rewind.is_some()
            || self.agents
    }
}

#[derive(Clone, Copy)]
enum Review {
    Transcript(EntryId, usize),
    Focus(usize),
}

#[derive(Default)]
pub(crate) struct ReaderState {
    seen: Option<Focus>,
    pending: Option<(u64, Focus)>,
    delivered: Option<(Focus, Instant)>,
    opened: Option<Instant>,
    decision_ready: bool,
    review: Option<Review>,
    review_line: Option<(usize, usize, String)>,
    repeat: bool,
    started: bool,
    draft: Option<(String, usize)>,
    input_open: bool,
    pasted: Option<usize>,
    welcome_toast: Option<String>,
    side_answers: String,
}

impl ReaderState {
    pub(in crate::app) fn side_answer(
        &mut self,
        side: &crate::views::btw_overlay::BtwOverlayState,
    ) {
        record(&mut self.side_answers, "Side answer", side.question());
        record(&mut self.side_answers, "Result", &focus::btw_text(side));
    }
}

pub(super) fn invalidate(app: &mut AppView) {
    if let Some(state) = app.reader.as_mut() {
        state.seen = None;
        state.pending = None;
        state.delivered = None;
        state.opened = None;
    }
}

fn pane_row(
    name: &'static str,
    (row, index, total): (&str, usize, usize),
) -> (&'static str, String, usize, usize, &'static str) {
    (name, row.to_owned(), index, total, "Escape goes back")
}

fn prepare_focus(app: &mut AppView) {
    if let Some(index) = focus::session_row(app).and_then(|row| row.index) {
        if let Some(ActiveModal::SessionPicker { state, .. }) =
            focus::agent_mut(app).and_then(|a| a.active_modal.as_mut())
        {
            state.selected = index;
        } else if matches!(app.active_view, ActiveView::Welcome) {
            app.session_picker_state.selected = index;
        }
    }
    let rows = app.last_known_terminal_rows.max(1);
    let Some(root) = app
        .active_view
        .agent_id()
        .and_then(|id| app.agents.get_mut(&id))
    else {
        return;
    };
    let agent = match root.active_subagent.as_ref() {
        Some(id) if root.subagent_views.contains_key(id) => {
            root.subagent_views.get_mut(id).expect("existing child")
        }
        _ => root,
    };
    if let Some(extensions) = agent.extensions_modal.as_mut() {
        extensions.prepare_reader_rows();
    } else if let Some(viewer) = agent.line_viewer.as_mut() {
        viewer.list_state.prepare_layout(&viewer.lines, 80, rows);
    } else if let Some(viewer) = agent.block_viewer.as_mut() {
        viewer.prepare_reader(rows);
    } else {
        match agent.active_pane {
            ActivePane::Queue => agent.sync_queue_pane(),
            ActivePane::Todo => agent.todo.prepare_reader(rows),
            ActivePane::Tasks => {
                agent.sync_tasks_pane();
                agent.tasks.prepare_reader(rows);
            }
            ActivePane::Catalog => {
                agent.catalog.sync_from_bundle(&app.bundle_state);
                agent.catalog.prepare_reader(rows);
            }
            _ => {}
        }
    }
}

pub(super) fn input_finished(app: &mut AppView, before: (ActiveView, Option<String>)) {
    if let Some(root) = before.0.agent_id().and_then(|id| app.agents.get_mut(&id)) {
        root.reader_decision = None;
        if let Some(child) = before.1.and_then(|id| root.subagent_views.get_mut(&id)) {
            child.reader_decision = None;
        }
    }
    let current = Focus::current(app);
    if let Some(state) = app.reader.as_mut() {
        state.decision_ready = false;
        if state.seen.as_ref().is_some_and(|seen| *seen != current) {
            state.repeat |= state.delivered.is_some() || state.pending.is_some();
            state.delivered = None;
            state.pending = None;
            if state
                .seen
                .as_ref()
                .is_some_and(|old| !old.same_question(&current))
            {
                state.opened = None;
            }
        }
    }
}

pub(super) fn decision_ready(app: &AppView) -> bool {
    app.reader
        .as_ref()
        .is_some_and(|state| state.decision_ready)
}

pub(super) fn note_paste(app: &mut AppView, count: usize) {
    app.reader.get_or_insert_with(Default::default).pasted = Some(count);
}

pub(super) fn end_input(app: &mut AppView, writer: &mut TermWriter) -> std::io::Result<()> {
    if let Some(state) = app.reader.as_mut()
        && std::mem::take(&mut state.input_open)
    {
        writer.write_all(b"\r\n")?;
        writer.flush()?;
    }
    Ok(())
}

pub(super) fn present(app: &mut AppView, writer: &mut TermWriter) -> std::io::Result<()> {
    let mut state = app.reader.take().unwrap_or_default();
    let mut out = String::new();
    let dream_notice = app.reader_dream_notice(None);
    if !state.started {
        record(
            &mut out,
            "Screen reader (preview).",
            "F6 repeats focus. F7 or /transcript reviews text. Settings saves this mode.",
        );
        state.started = true;
    }
    if let Some(lines) = dream_notice.as_ref() {
        for line in lines {
            record(&mut out, "Memory notice", line);
        }
    }
    prepare_focus(app);
    let focus = Focus::current(app);
    if state
        .seen
        .as_ref()
        .is_none_or(|old| !old.same_question(&focus))
    {
        state.opened = None;
    }
    if state.seen.as_ref() != Some(&focus) {
        state.delivered = None;
        state.pending = None;
    }
    let repeat = std::mem::take(&mut state.repeat);
    let redraw = state.seen.as_ref() != Some(&focus)
        || repeat
        || focus.peer.is_some()
            && state.pending.is_none()
            && focus::agent(app)
                .and_then(|a| a.peer.dialog())
                .is_some_and(|dialog| !dialog.fits() && !dialog.is_expired());
    if state
        .seen
        .as_ref()
        .is_some_and(|old| old.view != focus.view || old.binding != focus.binding)
    {
        state.review = None;
    }
    let waiting = focus.actionable();
    if waiting
        && state.seen.as_ref() != Some(&focus)
        && !matches!(state.review, Some(Review::Focus(_)))
        && state.review.take().is_some()
    {
        record(
            &mut out,
            "Notice",
            "Review paused for a question. F7 reviews the question.",
        );
    }
    let (active, child) = app.focus_signature();
    for (id, root) in &mut app.agents {
        if active != ActiveView::Agent(*id) || child.is_some() {
            background(root, active == ActiveView::Agent(*id), &mut out);
        }
        for (sid, view) in &mut root.subagent_views {
            if active != ActiveView::Agent(*id) || child.as_ref() != Some(sid) {
                background(view, false, &mut out);
            }
        }
    }
    if let Some(agent) = focus::agent_mut(app) {
        if let Some(mut history) = agent.scrollback.reader.take() {
            if agent.session.loading_replay {
                *history = Default::default();
            } else {
                history.drain(&agent.scrollback, &mut out);
            }
            if redraw && waiting {
                history.close(&mut out);
            }
            agent.scrollback.reader = Some(history);
        }
    } else {
        let notice = app.welcome_toast.as_ref().map(|(text, _)| text);
        if state.welcome_toast.as_ref() != notice {
            if let Some(text) = notice {
                record(&mut out, "Notice", text);
            }
            state.welcome_toast = notice.cloned();
        }
    }
    out.push_str(&state.side_answers);
    if redraw {
        out.push_str(&focus.text);
        if repeat
            && let Some(agent) = focus::agent(app)
            && agent.active_pane == ActivePane::Btw
            && let Some(side) = agent.active_btw_state()
        {
            record(&mut out, "Result", &focus::btw_text(side));
        }
        if let Some(card) = &focus.card {
            out.push_str(&card.text);
        }
        if focus.peer.is_some()
            && let Some(dialog) = focus::agent(app).and_then(|a| a.peer.dialog())
        {
            let now = chrono::Utc::now().timestamp().max(0) as u64;
            for line in dialog.lines(now, 240) {
                record(&mut out, "Peer request", &line);
            }
        }
    }
    if state.review.is_some()
        && let Some((line, total, text)) = state.review_line.take()
    {
        record(
            &mut out,
            "Review",
            &format!("Line {} of {total}. {text}", line + 1),
        );
    }
    let draft = if !waiting {
        focus::agent(app)
            .filter(|agent| {
                agent.active_pane == ActivePane::Prompt
                    && !agent.modal_owns_input()
                    && !agent.prompt.any_dropdown_open()
            })
            .map(|agent| &agent.prompt)
    } else {
        None
    };
    let mut append = None;
    let pasted = state.pasted.take();
    if let Some(prompt) = draft {
        let (text, cursor) = (prompt.text(), prompt.cursor());
        let previous = state.draft.as_ref();
        if previous.is_none_or(|(old, caret)| old != text || *caret != cursor) || repeat {
            if let Some(count) = pasted {
                record(
                    &mut out,
                    "Pasted",
                    &format!(
                        "{count} characters. {} images in draft.",
                        prompt.images.len()
                    ),
                );
            } else if !repeat
                && !text.is_empty()
                && cursor == text.len()
                && let Some(suffix) = previous
                    .filter(|(old, caret)| *caret == old.len())
                    .and_then(|(old, _)| text.strip_prefix(old.as_str()))
                    .filter(|suffix| !suffix.is_empty() && !suffix.contains(['\r', '\n']))
            {
                append = Some(suffix);
            } else if !text.is_empty() || repeat {
                record(&mut out, "Input", &focus::prompt(prompt));
            }
            state.draft = Some((text.to_owned(), cursor));
        }
    } else {
        state.draft = None;
    }
    if !out.is_empty() && std::mem::take(&mut state.input_open) {
        out.insert_str(0, "\r\n");
    }
    if let Some(suffix) = append {
        let mut line = String::new();
        record(&mut line, "Input", suffix);
        if state.input_open {
            out.push_str(&line[6..line.len() - 2]);
        } else {
            out.push_str(line.trim_end_matches("\r\n"));
        }
        state.input_open = true;
    }
    let result = if out.is_empty() {
        Ok(())
    } else {
        writer
            .write_all(out.as_bytes())
            .and_then(|()| writer.flush())
    };
    if result.is_ok() {
        state.side_answers.clear();
    }
    if dream_notice.is_some() && result.is_ok() {
        let _ = app.reader_dream_notice(Some(writer.writer_sync().queued()));
    }
    if redraw && result.is_ok() && !out.is_empty() {
        let sequence = writer.writer_sync().queued();
        if matches!(app.active_view, ActiveView::Welcome) {
            app.record_reader_welcome(
                sequence,
                focus.trust,
                focus.consent.then_some(ConsentLegibility::Painted),
            );
        }
        if focus.actionable() {
            state.pending = Some((sequence, focus.clone()));
        }
        state.seen = Some(focus);
    }
    app.reader = Some(state);
    result
}

fn background(agent: &mut crate::app::agent_view::AgentView, covered: bool, out: &mut String) {
    if let Some(mut transcript) = agent.scrollback.reader.take() {
        let waiting = if covered {
            agent.pending_reader_card()
        } else {
            agent.front_card()
        };
        let requester = match &waiting {
            Some(CardId::Permission(_)) => agent
                .permission_queue
                .front()
                .and_then(|p| p.subagent_label.clone()),
            Some(CardId::McpElicitation(_)) => {
                agent.elicitation_view.as_ref().map(|view| view.title())
            }
            _ => None,
        };
        let waiting = waiting.map(|card| (card, covered));
        if let Some((status, question)) = transcript.background(&agent.scrollback, waiting)
            && !agent.session.loading_replay
        {
            let title = crate::views::session_title::entry_title(agent);
            let name = if question {
                requester.as_deref().unwrap_or(&title)
            } else {
                &title
            };
            let action = if covered && question {
                ". Escape returns from the sub-agent after closing any open viewer. Tab focuses the question if parked."
            } else {
                ""
            };
            record(out, status, &format!("{name}{action}"));
        }
        agent.scrollback.reader = Some(transcript);
    }
}

pub(super) fn written(app: &mut AppView, sequence: u64, flushed_at: Instant) {
    let Some(state) = app.reader.as_mut() else {
        return;
    };
    if state
        .pending
        .as_ref()
        .is_none_or(|(seq, _)| *seq != sequence)
    {
        return;
    }
    let (_, focus) = state.pending.take().expect("matching receipt");
    let opened = state.opened.unwrap_or(flushed_at);
    if Focus::current(app) != focus {
        return;
    }
    if let Some(agent) = focus::agent_mut(app) {
        if let Some(card) = &focus.card {
            agent.painted_card = Some((Some(card.id.clone()), opened));
            if let Some(permission) = agent.permission_queue.front_mut() {
                permission.painted_rows = card
                    .rows
                    .iter()
                    .map(|(i, label, _)| (*i, label.clone(), *i as u16))
                    .collect();
            }
        }
        if focus.peer.is_some()
            && let Some(dialog) = agent.peer.dialog()
        {
            dialog.reader_delivered();
        }
    }
    if let Some(picker) = &focus.picker {
        match focus::agent_mut(app).and_then(|a| a.active_modal.as_mut()) {
            Some(ActiveModal::SessionPicker { lanes, loading, .. }) => {
                lanes.note_draw(*loading, picker.index.is_some())
            }
            _ => app
                .session_picker_lanes
                .note_draw(app.session_picker_loading, picker.index.is_some()),
        }
    }
    if let Some(state) = app.reader.as_mut() {
        state.opened = Some(opened);
        state.delivered = Some((focus, flushed_at));
    }
}

pub(super) fn input(app: &mut AppView, key: &KeyEvent, arrived: Instant) -> Option<InputOutcome> {
    if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    prepare_focus(app);
    let focus = Focus::current(app);
    if app.registry.matches_id(ActionId::ReaderRepeat, key) {
        app.reader.get_or_insert_with(Default::default).repeat = true;
        return Some(InputOutcome::Changed);
    }
    if app.registry.matches_id(ActionId::ReaderReview, key) {
        open_review(app);
        return Some(InputOutcome::Changed);
    }
    if let Some(state) = app.reader.as_mut()
        && state.review.is_some()
    {
        if !focus.actionable() || state.seen.as_ref() == Some(&focus) {
            review_key(app, key.code);
            return Some(InputOutcome::Changed);
        }
        state.review = None;
    }
    let ready = key.kind == KeyEventKind::Press
        && !app.reconnect_pending
        && app.reader.as_ref().is_some_and(|state| {
            state
                .delivered
                .as_ref()
                .is_some_and(|(previous, flushed)| *previous == focus && arrived >= *flushed)
                && state
                    .opened
                    .is_some_and(|opened| arrived >= opened + CARD_REACTION_TIME)
        });
    app.reader
        .get_or_insert_with(Default::default)
        .decision_ready = ready;
    if let Some(agent) = focus::agent_mut(app) {
        agent.reader_decision = Some(ready);
    }

    None
}

pub(crate) fn repeat(app: &mut AppView) {
    if app.screen_mode.is_reader() {
        app.reader.get_or_insert_with(Default::default).repeat = true;
    }
}

pub(crate) fn open_review(app: &mut AppView) {
    let focus = Focus::current(app);
    let agent = focus::agent(app);
    if focus.actionable() || agent.is_none_or(|a| a.active_pane == ActivePane::Btw) {
        app.reader.get_or_insert_with(Default::default).review = Some(Review::Focus(0));
        review_key(app, KeyCode::Enter);
        return;
    }
    let agent = agent.expect("active agent");
    let sb = &agent.scrollback;
    let selected = sb
        .selected()
        .filter(|_| agent.active_pane == ActivePane::Scrollback)
        .and_then(|i| sb.entry(i));
    let Some(entry) = selected.or_else(|| {
        (0..sb.len())
            .rev()
            .filter_map(|i| sb.entry(i))
            .find(|e| !matches!(e.block, RenderBlock::Thinking(_)))
    }) else {
        app.show_toast("No transcript to review");
        return;
    };
    let id = entry.id;
    app.reader.get_or_insert_with(Default::default).review = Some(Review::Transcript(id, 0));
    review_key(app, KeyCode::Enter);
}

fn review_key(app: &mut AppView, key: KeyCode) {
    let Some(mut state) = app.reader.take() else {
        return;
    };
    if key == KeyCode::Esc {
        state.review = None;
        state.repeat = true;
    } else if let Some(Review::Focus(line)) = state.review {
        let focus = Focus::current(app);
        let mut detail = focus.text;
        if let Some(agent) = focus::agent(app) {
            if let Some(card) = focus::describe_card(agent, usize::MAX) {
                detail = card.text;
            } else if agent.active_pane == ActivePane::Btw
                && let Some(side) = agent.active_btw_state()
            {
                record(&mut detail, "Result", &focus::btw_text(side));
            }
        }
        let text = &detail;
        let total = text.lines().count();
        let line = match key {
            KeyCode::Up => line.saturating_sub(1),
            KeyCode::Down => line.saturating_add(1),
            KeyCode::Home => 0,
            KeyCode::End => total.saturating_sub(1),
            _ => line,
        }
        .min(total.saturating_sub(1));
        state.review = Some(Review::Focus(line));
        state.review_line = text
            .lines()
            .nth(line)
            .map(|row| (line, total, row.to_owned()));
    } else if let Some(Review::Transcript(id, line)) = state.review
        && let Some(agent) = focus::agent(app)
    {
        let sb = &agent.scrollback;
        if let Some(index) = sb.index_of_id(id) {
            let next = match key {
                KeyCode::Home => (0..sb.len())
                    .filter_map(|i| sb.entry(i))
                    .find(|e| !matches!(e.block, RenderBlock::Thinking(_))),
                KeyCode::End => (0..sb.len())
                    .rev()
                    .filter_map(|i| sb.entry(i))
                    .find(|e| !matches!(e.block, RenderBlock::Thinking(_))),
                KeyCode::PageUp => (0..index)
                    .rev()
                    .filter_map(|i| sb.entry(i))
                    .find(|e| !matches!(e.block, RenderBlock::Thinking(_))),
                KeyCode::PageDown => (index + 1..sb.len())
                    .filter_map(|i| sb.entry(i))
                    .find(|e| !matches!(e.block, RenderBlock::Thinking(_))),
                _ => None,
            };
            let entry = next.or_else(|| sb.get_by_id(id)).expect("existing entry");
            let mut description = String::new();
            lines::describe(&mut description, &entry.block, true);
            let total = description.lines().count();
            let line = match key {
                KeyCode::Up => line.saturating_sub(1),
                KeyCode::Down => line.saturating_add(1),
                _ if entry.id != id => 0,
                _ => line,
            }
            .min(total.saturating_sub(1));
            state.review = Some(Review::Transcript(entry.id, line));
            state.review_line = description
                .lines()
                .nth(line)
                .map(|text| (line, total, text.to_owned()));
        } else {
            state.review = None;
            app.show_toast("This transcript entry is no longer available");
        }
    }
    app.reader = Some(state);
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::app::ScreenMode;
    use crate::app::actions::Action;
    use crate::render::draw::{WriterEvent, WriterSync, flush_payload_for_test};
    use crate::views::modal::{CancelTurnChoice, CancelTurnViewState};

    pub(in crate::app) fn reader_agent() -> AppView {
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        app.screen_mode = ScreenMode::Reader;
        let agent = focus::agent_mut(&mut app).unwrap();
        agent.active_pane = ActivePane::Prompt;
        agent.prompt.set_screen_mode(ScreenMode::Reader);
        app
    }

    fn send(
        app: &mut AppView,
        code: KeyCode,
        modifiers: KeyModifiers,
        at: Instant,
    ) -> InputOutcome {
        app.handle_input_at_with_paste_provenance(
            &Event::Key(KeyEvent::new(code, modifiers)),
            at,
            crate::app::app_view::PasteProvenance::Terminal,
        )
    }

    pub(in crate::app) fn write_focus(app: &mut AppView) -> (String, Instant) {
        write_focus_after(app, Instant::now())
    }

    fn write_focus_after(app: &mut AppView, earliest: Instant) -> (String, Instant) {
        let (tx, frames) = std::sync::mpsc::channel();
        let (sync, mut receipts) = WriterSync::new_for_test();
        let mut writer = TermWriter::new(tx, sync.clone()).unwrap();
        present(app, &mut writer).unwrap();
        let payload = frames.try_recv().unwrap();
        let text = std::str::from_utf8(payload.data()).unwrap().to_owned();
        flush_payload_for_test(&payload, &sync).unwrap();
        let WriterEvent::Written {
            sequence,
            flushed_at,
        } = receipts.try_recv().unwrap()
        else {
            panic!("write failed");
        };
        let flushed_at = flushed_at.max(earliest);
        app.welcome_frame_written(sequence, flushed_at);
        (text, flushed_at)
    }

    #[test]
    fn commits_require_written_question_and_current_target() {
        use crate::app::agent_view::test_fixtures::make_plan_approval_view_state;
        use crate::app::app_view::tests::{test_app, welcome_session_entry};
        use crate::views::trust_modal::{TrustModalState, TrustSnapshot, TrustStatus};

        let mut app = reader_agent();
        let agent = focus::agent_mut(&mut app).unwrap();
        agent.plan_approval_view = Some(make_plan_approval_view_state());
        agent.show_plan_preview();
        assert!(agent.line_viewer.is_some());
        let at = Instant::now();
        send(&mut app, KeyCode::Down, KeyModifiers::NONE, at);
        assert!(matches!(
            send(&mut app, KeyCode::Char('t'), KeyModifiers::NONE, at),
            InputOutcome::Changed
        ));
        let (text, at) = write_focus(&mut app);
        assert!(text.contains("T implements in a new tab"));
        assert!(matches!(
            send(
                &mut app,
                KeyCode::Char('t'),
                KeyModifiers::NONE,
                at + CARD_REACTION_TIME
            ),
            InputOutcome::Action(Action::ImplementPlanInNewTab)
        ));

        let mut app = reader_agent();
        focus::agent_mut(&mut app).unwrap().active_modal = Some(ActiveModal::FolderTrust {
            state: Box::new(TrustModalState::new(TrustSnapshot {
                cwd: "sample".into(),
                key: Some("sample".into()),
                status: TrustStatus::Undecided,
                rows: Vec::new(),
            })),
        });
        let at = Instant::now();
        send(&mut app, KeyCode::Char('t'), KeyModifiers::NONE, at);
        assert!(matches!(
            send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE, at),
            InputOutcome::Changed
        ));
        let (text, at) = write_focus(&mut app);
        assert!(text.contains("sample Trust this folder?"));
        assert!(matches!(
            send(&mut app, KeyCode::Char('y'), KeyModifiers::NONE, at + CARD_REACTION_TIME),
            InputOutcome::Action(Action::SendSlashCommandPreservingDraft(command))
                if command == crate::views::trust_modal::GRANT_COMMAND
        ));

        let mut app = test_app();
        app.screen_mode = ScreenMode::Reader;
        app.session_picker_entries = Some(vec![
            welcome_session_entry("alpha"),
            welcome_session_entry("bravo"),
        ]);
        app.session_picker_state.search_active = true;
        app.session_picker_state.set_query("alpha");
        let (text, at) = write_focus(&mut app);
        assert!(text.contains("alpha in"));
        let at = at + CARD_REACTION_TIME;
        send(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL, at);
        for c in "bravo".chars() {
            send(&mut app, KeyCode::Char(c), KeyModifiers::NONE, at);
        }
        assert_eq!(app.session_picker_state.query(), "bravo");
        assert!(!matches!(
            send(&mut app, KeyCode::Char('w'), KeyModifiers::CONTROL, at),
            InputOutcome::Action(Action::PickSessionInWorktree(_))
        ));
        let (text, at) = write_focus(&mut app);
        assert!(text.contains("bravo in"));
        assert!(matches!(
            send(
                &mut app,
                KeyCode::Char('w'),
                KeyModifiers::CONTROL,
                at + CARD_REACTION_TIME
            ),
            InputOutcome::Action(Action::PickSessionInWorktree(1))
        ));
    }

    #[test]
    fn server_question_reads_the_choice_and_expanded_cursor() {
        use crate::views::elicitation_view::{ElicitationViewState, tests::multi_select_req};
        use fuigo_tools::mcp_elicitation::McpElicitModeFields;
        use serde_json::json;

        let mut app = reader_agent();
        let mut req = multi_select_req();
        let McpElicitModeFields::Form {
            requested_schema: Some(schema),
        } = &mut req.mode
        else {
            panic!("expected form");
        };
        schema["properties"]["choice"] = json!({
            "type": "string", "enum": ["red", "blue"], "default": "red"
        });
        let agent = focus::agent_mut(&mut app).unwrap();
        let mut view = ElicitationViewState::from_request(req, None, None);
        let index = view
            .form()
            .unwrap()
            .fields
            .iter()
            .position(|f| f.spec.name == "choice")
            .unwrap();
        view.form_mut().unwrap().field_cursor = index;
        agent.elicitation_view = Some(view);

        let (_, at) = write_focus(&mut app);
        send(
            &mut app,
            KeyCode::Right,
            KeyModifiers::NONE,
            at + CARD_REACTION_TIME,
        );
        let (text, _) = write_focus(&mut app);
        assert!(text.contains("Option 2 of 2. blue. Selected"), "{text}");

        let view = focus::agent_mut(&mut app)
            .unwrap()
            .elicitation_view
            .as_mut()
            .unwrap();
        let index = view
            .form()
            .unwrap()
            .fields
            .iter()
            .position(|f| f.spec.name == "countries")
            .unwrap();
        view.form_mut().unwrap().field_cursor = index;
        assert!(view.enter_edit_or_options());
        let (_, at) = write_focus(&mut app);
        send(
            &mut app,
            KeyCode::Down,
            KeyModifiers::NONE,
            at + CARD_REACTION_TIME,
        );
        let (text, _) = write_focus(&mut app);
        assert!(
            text.contains("Focused option 2 of 3. United Kingdom. Unselected"),
            "{text}"
        );
    }

    #[test]
    fn typing_survives_each_written_form_update() {
        use crate::views::elicitation_view::{ElicitationViewState, tests::form_req};
        use std::time::Duration;

        let mut app = reader_agent();
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        focus::agent_mut(&mut app).unwrap().elicitation_view = Some(
            ElicitationViewState::from_request(form_req(), None, Some(tx)),
        );

        let (_, opened) = write_focus(&mut app);
        let at = opened + CARD_REACTION_TIME;
        send(&mut app, KeyCode::Char('a'), KeyModifiers::NONE, at);
        let (text, at) = write_focus_after(&mut app, at);
        assert!(text.contains("Value a\r\n"));
        let at = at + Duration::from_millis(100);
        for c in "b@example.com".chars() {
            send(&mut app, KeyCode::Char(c), KeyModifiers::NONE, at);
        }
        let (text, at) = write_focus_after(&mut app, at);
        assert!(text.contains("Value ab@example.com\r\n"));
        for _ in 0..3 {
            send(&mut app, KeyCode::Tab, KeyModifiers::NONE, at);
        }
        let (text, at) = write_focus_after(&mut app, at);
        assert!(text.contains("Accept selected"));
        send(&mut app, KeyCode::Enter, KeyModifiers::NONE, at);
        let response = rx
            .try_recv()
            .expect("the updated form was written after the opening guard")
            .unwrap();
        let reply: serde_json::Value = serde_json::from_str(response.0.get()).unwrap();
        assert_eq!(reply["outcome"], "accept");
        assert_eq!(reply["content"]["email"], "ab@example.com");
    }

    #[test]
    fn prompt_says_what_enter_does_in_the_active_mode() {
        use crate::app::agent_view::PromptInputMode;

        let mut app = reader_agent();
        send(
            &mut app,
            KeyCode::Char('!'),
            KeyModifiers::NONE,
            Instant::now(),
        );
        let (text, _) = write_focus(&mut app);
        assert!(text.contains("Bash prompt. Enter runs the shell command."));
        let agent = focus::agent_mut(&mut app).unwrap();
        agent.prompt_input_mode = PromptInputMode::Remember;
        agent.multiline_mode = true;
        let (text, _) = write_focus(&mut app);
        assert!(text.contains("Remember prompt. Multiline. Enter inserts a newline. Shift+Enter submits the memory note."));
    }

    #[test]
    fn side_results_are_read_once_and_history_waits_for_review() {
        use crate::app::actions::{Effect, TaskResult};
        use crate::app::dispatch::dispatch;
        use crate::views::btw_overlay::{BtwSavedAnswer, BtwSavedHistory};

        let mut app = reader_agent();
        let id = app.active_view.agent_id().unwrap();
        let agent = focus::agent_mut(&mut app).unwrap();
        agent.scrollback.set_reader(true);
        agent.btw_history_pending = true;
        let epoch = agent.session_binding_epoch;
        dispatch(
            Action::TaskComplete(TaskResult::BtwHistoryLoaded {
                agent_id: id,
                binding_epoch: epoch,
                result: Ok(BtwSavedHistory {
                    answers: vec![BtwSavedAnswer {
                        question: "Earlier question".into(),
                        answer: "Earlier response".into(),
                    }],
                    truncated: None,
                }),
            }),
            &mut app,
        );
        let (text, _) = write_focus(&mut app);
        assert!(!text.contains("Earlier response"));

        for (result, expected) in [
            (Ok("Live answer"), "Live answer"),
            (Err("Request failed"), "Request failed"),
        ] {
            let effects = dispatch(
                Action::SendBtw {
                    question: "What changed?".into(),
                    images: Vec::new(),
                },
                &mut app,
            );
            let request_id = effects
                .iter()
                .find_map(|effect| match effect {
                    Effect::SendBtw { request_id, .. } => *request_id,
                    _ => None,
                })
                .expect("side question was sent");
            for _ in 0..2 {
                dispatch(
                    Action::TaskComplete(TaskResult::BtwResponse {
                        agent_id: id,
                        result: result.map(str::to_owned).map_err(str::to_owned),
                        request_id: Some(request_id),
                    }),
                    &mut app,
                );
            }
            let (text, at) = write_focus(&mut app);
            assert_eq!(text.matches(expected).count(), 1);
            send(&mut app, KeyCode::Esc, KeyModifiers::NONE, at);
            repeat(&mut app);
            let (text, _) = write_focus(&mut app);
            assert!(!text.contains(expected), "{text}");
        }

        let agent = focus::agent_mut(&mut app).unwrap();
        agent.show_btw_tab(0);
        agent.active_pane = ActivePane::Btw;
        repeat(&mut app);
        let (text, _) = write_focus(&mut app);
        assert!(text.contains("Earlier response"));
    }

    #[test]
    fn focus_reads_the_selected_agent_and_transcript_row() {
        use crate::app::dispatch::dispatch;
        use crate::views::agents_modal::AgentsModalState;

        let mut app = reader_agent();
        let dir = tempfile::tempdir().unwrap();
        let modal = AgentsModalState::new(
            dir.path(),
            &Default::default(),
            &Default::default(),
            None,
            None,
            None,
        );
        let selected = modal.agents[1].name.clone();
        let total = modal.agents.len();
        focus::agent_mut(&mut app).unwrap().agents_modal = Some(modal);
        send(&mut app, KeyCode::Down, KeyModifiers::NONE, Instant::now());
        let (text, _) = write_focus(&mut app);
        assert!(
            text.contains(&selected) && text.contains(&format!("2 of {total}")),
            "{text}"
        );

        let agent = focus::agent_mut(&mut app).unwrap();
        agent.agents_modal = None;
        agent.active_pane = ActivePane::Scrollback;
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("First draft"));
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("Second draft"));
        agent.scrollback.set_selected(Some(1));
        let InputOutcome::Action(action) =
            send(&mut app, KeyCode::Up, KeyModifiers::NONE, Instant::now())
        else {
            panic!("expected scrollback navigation");
        };
        dispatch(action, &mut app);
        let (text, _) = write_focus(&mut app);
        assert!(
            text.contains("First draft") && text.contains("1 of 2"),
            "{text}"
        );
    }

    #[test]
    fn permission_requires_receipt_for_the_selected_scope() {
        use crate::views::permission_view::PermissionFocus;
        use agent_client_protocol::{PermissionOption, PermissionOptionKind};

        let mut app = crate::app::app_view::tests::test_app_with_agent();
        let id = app.active_view.agent_id().unwrap();
        app.screen_mode = ScreenMode::Reader;
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = ActivePane::Prompt;
        agent.prompt.set_screen_mode(ScreenMode::Reader);
        let mut permission =
            crate::app::agent_view::test_fixtures::make_followup_permission_state();
        permission.focus = PermissionFocus::Options;
        permission.title = "Approve writing sample.txt".into();
        permission.options.push(PermissionOption::new(
            agent_client_protocol::PermissionOptionId::new(std::sync::Arc::from("allow")),
            "Allow once".to_owned(),
            PermissionOptionKind::AllowOnce,
        ));
        agent.permission_queue.push_back(permission);

        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let send = |app: &mut AppView, at| {
            app.handle_input_at_with_paste_provenance(
                &enter,
                at,
                crate::app::app_view::PasteProvenance::Terminal,
            )
        };
        let granted = |out| matches!(out, InputOutcome::Action(Action::PermissionSelect(_)));
        let (tx, frames) = std::sync::mpsc::channel();
        let (sync, mut receipts) = WriterSync::new_for_test();
        let mut writer = TermWriter::new(tx, sync.clone()).unwrap();
        let early = Instant::now();

        present(&mut app, &mut writer).unwrap();
        let payload = frames.try_recv().unwrap();
        assert!(!granted(send(&mut app, early)));
        flush_payload_for_test(&payload, &sync).unwrap();
        let WriterEvent::Written {
            sequence,
            flushed_at,
        } = receipts.try_recv().unwrap()
        else {
            panic!("write failed")
        };
        app.welcome_frame_written(sequence, flushed_at);
        assert!(granted(send(&mut app, flushed_at + CARD_REACTION_TIME)));

        app.agents.get_mut(&id).unwrap().permission_queue[0].title =
            "Approve writing other.txt".into();
        assert!(!granted(send(&mut app, flushed_at + CARD_REACTION_TIME)));
    }

    #[test]
    fn welcome_trust_waits_for_the_text_batch() {
        use crate::app::app_view::{AuthState, TrustState};

        let mut app = crate::app::app_view::tests::test_app();
        app.screen_mode = ScreenMode::Reader;
        app.auth_state = AuthState::Done;
        app.set_trust_state(TrustState::Pending {
            workspace: "workspace".into(),
            upgrade: false,
            painted_at: None,
        });
        let (tx, frames) = std::sync::mpsc::channel();
        let (sync, mut receipts) = WriterSync::new_for_test();
        let writer = TermWriter::new(tx, sync.clone()).unwrap();
        let mut terminal = fuigo_ratatui_inline::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(writer),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap();
        app.draw(&mut terminal);
        let frame = frames.try_recv().unwrap();
        assert!(
            std::str::from_utf8(frame.data())
                .unwrap()
                .contains("Folder trust workspace\r\n")
        );
        assert!(matches!(
            app.trust_state,
            TrustState::Pending {
                painted_at: None,
                ..
            }
        ));
        flush_payload_for_test(&frame, &sync).unwrap();
        let WriterEvent::Written {
            sequence,
            flushed_at,
        } = receipts.try_recv().unwrap()
        else {
            panic!("write failed")
        };
        app.welcome_frame_written(sequence, flushed_at);
        assert!(
            matches!(app.trust_state, TrustState::Pending { painted_at: Some(at), .. } if at == flushed_at)
        );
    }

    #[test]
    fn cancel_choice_requires_text_written_for_this_card() {
        let mut app = crate::app::app_view::tests::test_app_with_agent();
        let id = app.active_view.agent_id().unwrap();
        app.screen_mode = ScreenMode::Reader;
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = ActivePane::Prompt;
        agent.prompt.set_screen_mode(ScreenMode::Reader);
        let card = || CancelTurnViewState {
            active_idx: 0,
            running_count: 2,
        };
        agent.cancel_turn_view = Some(card());
        agent.cancel_turn_reader_id = next_card_id();

        let enter = Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let send = |app: &mut AppView, at| {
            app.handle_input_at_with_paste_provenance(
                &enter,
                at,
                crate::app::app_view::PasteProvenance::Terminal,
            )
        };
        let (tx, frames) = std::sync::mpsc::channel();
        let (sync, mut receipts) = WriterSync::new_for_test();
        let mut writer = TermWriter::new(tx, sync.clone()).unwrap();
        let early = Instant::now();
        assert!(!matches!(
            send(&mut app, early),
            InputOutcome::Action(Action::CancelTurnChoice(_))
        ));
        present(&mut app, &mut writer).unwrap();
        let payload = frames.try_recv().unwrap();
        assert!(
            payload
                .data()
                .windows(b"Selected option 1 Stop running\r\n".len())
                .any(|bytes| bytes == b"Selected option 1 Stop running\r\n")
        );
        assert!(!matches!(
            send(&mut app, early),
            InputOutcome::Action(Action::CancelTurnChoice(_))
        ));
        flush_payload_for_test(&payload, &sync).unwrap();
        let WriterEvent::Written {
            sequence,
            flushed_at,
        } = receipts.try_recv().unwrap()
        else {
            panic!("write failed")
        };
        app.welcome_frame_written(sequence, flushed_at);
        assert!(!matches!(
            send(&mut app, early),
            InputOutcome::Action(Action::CancelTurnChoice(_))
        ));
        let ready = flushed_at + CARD_REACTION_TIME;
        assert!(matches!(
            send(&mut app, ready),
            InputOutcome::Action(Action::CancelTurnChoice(CancelTurnChoice::StopRunning))
        ));

        let agent = app.agents.get_mut(&id).unwrap();
        agent.cancel_turn_view = Some(card());
        agent.cancel_turn_reader_id = next_card_id();
        assert!(!matches!(
            send(&mut app, ready),
            InputOutcome::Action(Action::CancelTurnChoice(_))
        ));
    }
}
