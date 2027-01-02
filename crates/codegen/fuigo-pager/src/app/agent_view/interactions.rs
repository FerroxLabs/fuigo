//! Blocking interaction cards: permission prompts, the question view, and the cancel-turn confirm flow (keys, mouse, and submit paths).
use super::key_owner::{BlockingCard, CardId, KeyOwner};
#[cfg(test)]
use super::test_fixtures;
use super::{
    AgentView, MULTI_CLICK_TIMEOUT_MS, PeekAnswerOutcome, question_visible_h,
    translate_local_submit,
};
#[cfg(test)]
use crate::actions::ActionRegistry;
use crate::app::actions::Action;
use crate::app::app_view::InputOutcome;
use crate::input::key::RowWalk;
use crate::key;
use crate::views::modal::CancelTurnChoice;
use crate::views::prompt_widget::{EnterOutcome, PromptEvent};
use crate::views::question_view::QUESTION_VIEW_HPAD;
#[cfg(test)]
use crossterm::event::Event;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use std::time::Instant;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuestionSwitch {
    Next,
    Prev,
}
/// How long after a plain text key the permission card treats the next keys as more of the same typing (P152).
/// Typed characters arrive well inside this; a deliberate answer after reading the prompt comes later.
const PERMISSION_TYPING_WINDOW: std::time::Duration = std::time::Duration::from_millis(700);
/// Shown when a key that would answer the permission prompt arrived inside a burst of typing and was held.
const PERMISSION_TYPING_HELD_NOTICE: &str =
    "Typing paused: answer the permission prompt with the arrow keys and Enter";
/// How long a card must have been on the screen before a key can be an answer to it, when the last key went elsewhere.
pub(in crate::app) const CARD_REACTION_TIME: std::time::Duration =
    std::time::Duration::from_millis(300);
const _: () = assert!(MULTI_CLICK_TIMEOUT_MS <= CARD_REACTION_TIME.as_millis());
/// Shown when a key or click meant for what was there before arrived at a card that had just opened or come to the front.
const CARD_HELD_NOTICE: &str = "This card just opened: pause a moment, then answer it";
/// Shown when the chosen row was not readable in the last frame, so it was not answered.
const OPTION_NOT_SHOWN_NOTICE: &str =
    "That option is not fully on the screen: enlarge the terminal, or Ctrl+C to cancel";
const RULE_NOT_SHOWN_NOTICE: &str =
    "That rule does not fit on the screen: widen the terminal, or shorten it with \u{2190} or e";
/// Shown when the Enter that ended a message typed into the composer arrived at a card that had just opened over it.
const QUESTION_TYPING_HELD_NOTICE: &str =
    "Typing paused: answer the question with the arrow keys and Enter";
const CARRIED_ENTER_HELD_NOTICE: &str =
    "Typing paused: press Enter again to send what is on the card";
/// The run of plain keys typed on a question card's answer rows (W-TUI-54): a key that follows another inside the typing
/// window is part of a typed answer, unless it repeats navigation (`jj`) or digits (`12`).
#[derive(Debug, Clone)]
pub(super) struct QuestionBurst {
    at: Instant,
    last: QuestionKey,
    /// What the run typed so far that did not pick anything; it opens the typed answer.
    typed: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuestionKey {
    Move,
    Digit,
    Letter,
}
/// A permission option that grants beyond the current call: Fuigo's global always-approve row, or an ACP
/// `AllowAlways` option (P152).
fn is_broad_grant(opt: &agent_client_protocol::PermissionOption) -> bool {
    fuigo_workspace::permission::is_enable_always_approve_option(opt)
        || opt.kind == agent_client_protocol::PermissionOptionKind::AllowAlways
}
fn is_reject(opt: &agent_client_protocol::PermissionOption) -> bool {
    use agent_client_protocol::PermissionOptionKind::{RejectAlways, RejectOnce};
    matches!(opt.kind, RejectOnce | RejectAlways)
}
/// Move `perm`'s cursor off a broad grant onto its first `AllowOnce` row, if it has one.
fn unfocus_broad_grant(perm: &mut crate::views::permission_view::PermissionViewState) {
    if !perm
        .options
        .get(perm.active_idx)
        .is_some_and(is_broad_grant)
    {
        return;
    }
    if let Some(idx) = perm.options.iter().position(|o| {
        o.kind == agent_client_protocol::PermissionOptionKind::AllowOnce && !is_broad_grant(o)
    }) {
        perm.active_idx = idx;
    }
}
/// The keys that move a card's cursor up or down a row and end a typing burst: Up, Down, Ctrl+J and Ctrl+K.
fn moves_row(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Up | KeyCode::Down)
        || (key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('j' | 'k')))
}
impl AgentView {
    /// P152 (e2e lane M #4): text typed straight through an open permission prompt (the user was writing their next
    /// message when it appeared) must not answer it. Letters are not selector keys, but a digit, `e`, `j`/`k` and the
    /// Enter that ends the burst are. So every plain text key on the option rows starts or extends a typing burst, and
    /// inside a burst those answering keys are held. Up, Down and Ctrl+J/K end a burst; inside one, the other keys that
    /// edit a message (Tab, Left/Right, Home/End, Ctrl and Alt chords) extend it.
    /// Returns `Some(outcome)` when the key was consumed here.
    fn permission_typing_guard(&mut self, key: &KeyEvent) -> Option<InputOutcome> {
        use crate::views::permission_view::PermissionFocus;
        let front = self
            .permission_queue
            .front()
            .filter(|p| p.focus == PermissionFocus::Options)
            .map(|p| p.id);
        let front_id = front?;
        let now = self.arrived();
        // A burst belongs to the card it was typed at; a new card starts clean.
        let typing = self.recently_typed(now)
            || self.permission_typed_at.is_some_and(|(id, t)| {
                id == front_id && now.saturating_duration_since(t) < PERMISSION_TYPING_WINDOW
            });
        let plain = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            // A reject is never held, whatever was typed before it
            KeyCode::Char(c) if plain && self.digit_is_reject(c) => None,
            KeyCode::Char(c) if plain => {
                let shortcut = self.permission_shortcut(c);
                if !c.is_ascii_digit()
                    && (typing || !shortcut)
                    && self.start_permission_feedback(key)
                {
                    return Some(InputOutcome::Changed);
                }
                let answers_or_moves = c.is_ascii_digit() || shortcut;
                if answers_or_moves && !typing {
                    // A deliberate selector key, not typing. A digit that lands on a broad grant only moves the
                    // cursor there, and it starts the typing window: `1`, Enter typed as a one-character message
                    // must not grant beyond this call, so the Enter right after it is held (Fable P152 MEDIUM).
                    let lands_on_broad_grant = c
                        .to_digit(10)
                        .and_then(|d| d.checked_sub(1))
                        .and_then(|idx| self.permission_queue.front()?.options.get(idx as usize))
                        .is_some_and(is_broad_grant);
                    if lands_on_broad_grant {
                        self.permission_typed_at = Some((front_id, now));
                    }
                    return None;
                }
                self.permission_typed_at = Some((front_id, now));
                // P152: typing never leaves a broad grant focused. A message that began with a digit
                // may have moved the cursor onto an "allow always" / always-approve row; once it is clearly text, the
                // cursor goes back to the narrowest allow row, so a later Enter can grant no more than once.
                self.unfocus_broad_grant_while_typing();
                if answers_or_moves {
                    self.show_toast(PERMISSION_TYPING_HELD_NOTICE);
                    return Some(InputOutcome::Changed);
                }
                // A letter on a card with no reject row: there is nowhere to put the text.
                None
            }
            KeyCode::Enter if typing && !self.active_is_reject() => {
                // A held-down Enter repeats: only a pause or an arrow key ends the window.
                self.permission_typed_at = Some((front_id, now));
                self.show_toast(PERMISSION_TYPING_HELD_NOTICE);
                Some(InputOutcome::Changed)
            }
            // `1 line`, Backspace, Enter and `1`, Backspace, Enter must not
            // grant). They do nothing on the option rows, so they always start or extend a burst, and take the cursor
            // off a broad grant a digit put it on.
            KeyCode::Backspace | KeyCode::Delete => {
                self.permission_typed_at = Some((front_id, now));
                self.unfocus_broad_grant_while_typing();
                None
            }
            KeyCode::Enter => None,
            // Inside a burst, a key that edits a message (Tab, Left/Right, Home/End, Ctrl+W, Alt+B, ...) is more of it.
            _ if typing && !moves_row(key) => {
                self.permission_typed_at = Some((front_id, now));
                None
            }
            _ => {
                // Arrow keys, Tab, PageUp/PageDown and Ctrl chords (Ctrl+J/K move rows too) are deliberate
                // navigation: they end a burst, so the Enter the held-key notice asks for is honoured.
                self.permission_typed_at = None;
                self.typed_at = None;
                None
            }
        }
    }
    fn digit_is_reject(&self, c: char) -> bool {
        c.to_digit(10)
            .and_then(|d| d.checked_sub(1))
            .and_then(|idx| self.permission_queue.front()?.options.get(idx as usize))
            .is_some_and(is_reject)
    }
    fn active_is_reject(&self) -> bool {
        self.permission_queue
            .front()
            .and_then(|p| p.options.get(p.active_idx))
            .is_some_and(is_reject)
    }
    /// Whether `c` is a control on the front card's option rows rather than text (W-TUI-35). Digits are handled apart.
    fn permission_shortcut(&self, c: char) -> bool {
        let Some(perm) = self.permission_queue.front() else {
            return false;
        };
        match c {
            'j' | 'k' => self.vim_mode,
            '<' | '>' => perm.has_adjustable_scope(),
            'e' => {
                perm.has_editable_bash_pattern()
                    && perm.options.get(perm.active_idx).is_none_or(|o| {
                        o.kind != agent_client_protocol::PermissionOptionKind::RejectOnce
                    })
            }
            _ => false,
        }
    }
    /// W-TUI-35: text typed on the option rows is feedback to the agent, on the card's reject row. `false` when the card has
    /// no such row.
    fn start_permission_feedback(&mut self, key: &KeyEvent) -> bool {
        let Some(perm) = self.permission_queue.front_mut() else {
            return false;
        };
        let Some(idx) = perm
            .options
            .iter()
            .position(|o| o.kind == agent_client_protocol::PermissionOptionKind::RejectOnce)
        else {
            return false;
        };
        perm.active_idx = idx;
        perm.focus = crate::views::permission_view::PermissionFocus::FollowupInput;
        self.permission_typed_at = None;
        self.composer_key_at = None;
        let _ = self.prompt.handle_key(key);
        true
    }
    /// Whether the last composer key is still inside the typing window.
    fn composing(&self) -> bool {
        let now = self.arrived();
        self.composer_key_at
            .is_some_and(|t| now.saturating_duration_since(t) < PERMISSION_TYPING_WINDOW)
    }
    /// A card's text field took over a message the user was typing into the composer: the Enter that ends that message must
    /// not send the card's text. It is held once, or until a pause when `grants` (the text is an always-allow pattern) or the
    /// card has just come to the front.
    fn carried_enter_guard(&mut self, key: &KeyEvent, grants: bool) -> Option<InputOutcome> {
        let now = self.arrived();
        let carried = self.recently_typed(now);
        if !self.composing() && !carried {
            return None;
        }
        self.composer_key_at = match key.code {
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete => Some(now),
            KeyCode::Enter if grants || carried => Some(now),
            _ if grants => self.composer_key_at,
            _ => None,
        };
        (key.code == KeyCode::Enter).then(|| {
            self.show_toast(CARRIED_ENTER_HELD_NOTICE);
            InputOutcome::Changed
        })
    }
    /// Move the front permission card's cursor off a broad grant (an `AllowAlways` row or the global always-approve
    /// row) onto its first `AllowOnce` row, if it has one.
    fn unfocus_broad_grant_while_typing(&mut self) {
        if let Some(perm) = self.permission_queue.front_mut() {
            unfocus_broad_grant(perm);
        }
    }
    /// Whether a plain text key arrived inside the typing window before `now` and no card answered it: the user is in the
    /// middle of a message, so the keys that follow are more of it.
    fn recently_typed(&self, now: Instant) -> bool {
        self.typed_at
            .is_some_and(|t| now.saturating_duration_since(t) < PERMISSION_TYPING_WINDOW)
    }
    /// When the input being handled was read by the app.
    pub(super) fn arrived(&self) -> Instant {
        self.input_arrived.unwrap_or_else(Instant::now)
    }
    /// R-319 (1) for the cards whose answers are not actions the check above sees (a question, the plan approval, the
    /// cancel-turn panel, an MCP elicitation): an input read before the card was painted, or inside the reaction time after
    /// it, never answers it. Typed text still opens the typing window. Returns whether the input is dropped.
    pub(super) fn holds_early_card_input(&mut self, ev: &crossterm::event::Event) -> bool {
        use crossterm::event::{Event, KeyEventKind};
        if self.prompt.slash_controller.screen_mode().is_reader() {
            return false;
        }
        let Some(card) = self.front_card() else {
            return false;
        };
        let arrived = self.arrived();
        if let CardId::Permission(id) = card {
            let Some(perm) = self.permission_queue.front() else {
                return false;
            };
            // Drop text typed through newly visible options. With no room for options, text can still reject.
            let fresh = self.painted_card.as_ref().is_some_and(|(painted, since)| {
                painted.as_ref() != Some(&card)
                    || arrived < *since
                    || !perm.painted_rows.is_empty() && arrived < *since + PERMISSION_TYPING_WINDOW
            });
            let text = matches!(ev, Event::Key(key) if key.kind != KeyEventKind::Release
                && matches!(key.code, KeyCode::Char(c) if !c.is_ascii_digit())
                && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT));
            let on_rows = perm.focus == crate::views::permission_view::PermissionFocus::Options;
            if !(fresh && text && on_rows) {
                return false;
            }
            self.typed_at = Some(arrived);
            self.permission_typed_at = Some((id, arrived));
            self.unfocus_broad_grant_while_typing();
            return true;
        }
        let early = self.painted_card.as_ref().is_some_and(|(painted, since)| {
            painted.as_ref() != Some(&card) || arrived < *since + CARD_REACTION_TIME
        }) && matches!(self.key_owner(), KeyOwner::Card(_) | KeyOwner::PlanApproval);
        if !early {
            return false;
        }
        match ev {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let text = matches!(key.code, KeyCode::Char(_))
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    || matches!(key.code, KeyCode::Backspace | KeyCode::Delete);
                if text {
                    self.typed_at = Some(arrived);
                }
                text || key.code == KeyCode::Enter
            }
            Event::Mouse(mouse) => mouse.kind == MouseEventKind::Down(MouseButton::Left),
            Event::Paste(_) => true,
            _ => false,
        }
    }
    /// What a key does to the typing window. Text typed at the composer, in a dashboard peek or at a
    /// question card (not the keys of a permission card's own rows, which `permission_typing_guard` sorts) opens it; the Enter that sends a message with no card open, and Tab or Esc with one, end it. An answer stamps
    /// it too (see `check_permission_answer`), so a held key never carries on into the next card.
    pub(crate) fn note_typing(
        &mut self,
        ev: &crossterm::event::Event,
        card_open: bool,
        permission_open: bool,
    ) {
        use crossterm::event::{Event, KeyEventKind};
        let Event::Key(key) = ev else {
            return;
        };
        if key.kind == KeyEventKind::Release {
            return;
        }
        let arrived = self.arrived();
        let plain = key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT;
        match key.code {
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete
                if plain && !permission_open =>
            {
                self.typed_at = Some(arrived);
            }
            KeyCode::Enter if !card_open => self.typed_at = None,
            KeyCode::Tab | KeyCode::Esc if card_open => self.typed_at = None,
            _ => {}
        }
    }
    pub(super) fn show_card_held_notice(&mut self) {
        self.show_toast(CARD_HELD_NOTICE);
    }
    /// The one way out for an answer to a permission card, by key, digit, click or pattern editor (W-SEC-11, W-SEC-17).
    /// Agent cards and dashboard peeks share `grant_is_timely`. A grant counts only if it is a
    /// fresh press (never a key repeat, no modifier but the binding's own), arrived after the card was painted while
    /// visible, after its last change of rows, and after the last answer or typing, each plus a reaction time, and if the
    /// last frame showed the row with the rule as it would be saved. Anything that rejects, Ctrl+C included, is never held.
    /// Every answer, held or not, opens the typing window, so a held key cannot carry on into the next card.
    pub(super) fn check_permission_answer(
        &mut self,
        ev: &crossterm::event::Event,
        outcome: InputOutcome,
        digit: bool,
    ) -> InputOutcome {
        let Some(perm) = self.permission_queue.front() else {
            return outcome;
        };
        let (idx, rejects) = match &outcome {
            InputOutcome::Action(Action::PermissionSelect(id)) => {
                let idx = perm.options.iter().position(|o| o.option_id == *id);
                (idx, idx.is_some_and(|i| is_reject(&perm.options[i])))
            }
            InputOutcome::Action(Action::PermissionFollowup(_) | Action::PermissionCancel) => {
                (None, true)
            }
            InputOutcome::Action(Action::SetYoloMode(true)) => (None, false),
            _ => return outcome,
        };
        if !self.decision_ready()
            && !matches!(&outcome, InputOutcome::Action(Action::PermissionCancel))
        {
            return InputOutcome::Changed;
        }
        let arrived = self.arrived();
        let yolo = matches!(outcome, InputOutcome::Action(Action::SetYoloMode(_)));
        let painted = self.painted_card.as_ref().and_then(|(card, since)| {
            (card.is_some() && *card == self.front_card()).then_some(*since)
        });
        if !rejects && !self.grant_is_timely(ev, arrived, yolo, painted) {
            // Held, and counted as typing: a held key keeps itself held, and the cursor leaves a broad grant
            self.typed_at = Some(arrived);
            self.permission_typed_at = Some((perm.id, arrived));
            self.unfocus_broad_grant_while_typing();
            self.show_card_held_notice();
            return InputOutcome::Changed;
        }
        let pattern = self
            .permission_pattern_edit
            .as_ref()
            .map(|edit| edit.buffer.as_str());
        if !rejects
            && let Some(i) = idx
            && !perm.shows(i, pattern)
        {
            let rule = perm.is_scoped_option(&perm.options[i]);
            self.show_toast(if rule && !perm.painted_rows.is_empty() {
                RULE_NOT_SHOWN_NOTICE
            } else {
                OPTION_NOT_SHOWN_NOTICE
            });
            return InputOutcome::Changed;
        }
        if digit && let Some(next) = self.permission_queue.get_mut(1) {
            unfocus_broad_grant(next);
        }
        self.typed_at = Some(arrived);
        outcome
    }
    /// Whether a grant that `ev` led to may count: see `check_permission_answer`.
    pub(in crate::app) fn grant_is_timely(
        &self,
        ev: &crossterm::event::Event,
        arrived: Instant,
        yolo: bool,
        painted: Option<Instant>,
    ) -> bool {
        use crossterm::event::{Event, KeyEventKind};
        if let Event::Key(key) = ev {
            let own = if yolo {
                KeyModifiers::CONTROL
            } else {
                KeyModifiers::NONE
            };
            if key.kind != KeyEventKind::Press || key.modifiers != own {
                return false;
            }
        }
        if let Event::Mouse(mouse) = ev
            && !mouse.modifiers.is_empty()
        {
            return false;
        }
        let Some(perm) = self.permission_queue.front() else {
            return false;
        };
        let settled = |since: Instant| arrived >= since + CARD_REACTION_TIME;
        let quiet = |at: Instant| arrived >= at + PERMISSION_TYPING_WINDOW + CARD_REACTION_TIME;
        // While an `e` editor is still inside its window it may yet turn out to be a message
        painted.is_some_and(settled)
            && self.pattern_opened_at.is_none_or(quiet)
            && self.geometry_at.is_none_or(settled)
            && self.typed_at.is_none_or(quiet)
            && self
                .permission_typed_at
                .is_none_or(|(id, at)| id != perm.id || quiet(at))
    }
    /// Audit S9-F4: a card that opens while the user is busy elsewhere does not start on a broad grant. Call right after the
    /// card is queued.
    pub(crate) fn guard_new_permission_card(&mut self) {
        let busy = self.recently_typed(Instant::now());
        if busy
            && self.permission_queue.len() == 1
            && let Some(perm) = self.permission_queue.front_mut()
        {
            unfocus_broad_grant(perm);
        }
    }
    /// `e` opened the pattern editor, but an edit follows at once: it is a message that begins with
    /// `e`, so all of it is feedback, and none of it reaches a pattern. The editor closes and the `e` goes to the reject
    /// row's text; where the card has no reject row the text is dropped. Returns whether the editor was closed.
    fn close_pattern_editor_for_typing(&mut self) -> bool {
        let now = self.arrived();
        if self.permission_pattern_edit.is_none()
            || self
                .pattern_opened_at
                .is_none_or(|t| now.saturating_duration_since(t) >= PERMISSION_TYPING_WINDOW)
        {
            return false;
        }
        self.permission_pattern_edit = None;
        self.pattern_opened_at = None;
        let Some(perm) = self.permission_queue.front_mut() else {
            return false;
        };
        perm.focus = crate::views::permission_view::PermissionFocus::Options;
        let id = perm.id;
        let e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE);
        if !self.start_permission_feedback(&e) {
            self.permission_typed_at = Some((id, now));
            self.unfocus_broad_grant_while_typing();
        }
        true
    }
    /// The first edit inside the `e` window: any character, Backspace, Delete or Ctrl chord but Ctrl+C.
    fn e_typing_guard(&mut self, key: &KeyEvent) -> Option<InputOutcome> {
        let edits = matches!(key.code, KeyCode::Backspace | KeyCode::Delete)
            || matches!(key.code, KeyCode::Char(c) if !(c == 'c' && key.modifiers.contains(KeyModifiers::CONTROL)));
        if !edits || !self.close_pattern_editor_for_typing() {
            return None;
        }
        if self.permission_queue.front().is_some_and(|p| {
            p.focus == crate::views::permission_view::PermissionFocus::FollowupInput
        }) {
            let _ = self.prompt.handle_key(key);
        }
        Some(InputOutcome::Changed)
    }
    /// A paste inside the `e` window is the same message: it goes to the feedback text, never to the pattern.
    pub(super) fn e_typing_paste(&mut self, text: &str) -> bool {
        if !self.close_pattern_editor_for_typing() {
            return false;
        }
        if self.permission_queue.front().is_some_and(|p| {
            p.focus == crate::views::permission_view::PermissionFocus::FollowupInput
        }) {
            let _ = self.route_popup_paste(text);
        }
        true
    }
    /// Handle key input for the permission card.
    /// Like the question card it has an option-row mode and text modes (a followup message to the agent, and a hand-written always-allow pattern).
    /// `Esc` steps back down through them ([`AgentView::card_esc`]) and `Ctrl+C` is the only cancel.
    pub(super) fn handle_permission_key(&mut self, key: &KeyEvent) -> InputOutcome {
        use crate::views::permission_view::PermissionFocus;
        if key.code == KeyCode::Esc {
            return self.handle_card_esc();
        }
        if let Some(outcome) = self.card_swallows_send_now(key) {
            return outcome;
        }
        if let Some(outcome) = self.permission_typing_guard(key) {
            return outcome;
        }
        if let Some(outcome) = self.e_typing_guard(key) {
            return outcome;
        }
        if self
            .permission_queue
            .front()
            .is_some_and(|p| p.focus == PermissionFocus::PatternEdit)
            && let Some(outcome) = self.carried_enter_guard(key, true)
        {
            return outcome;
        }
        let perm_content_w = self
            .pane_areas
            .prompt
            .width
            .saturating_sub(QUESTION_VIEW_HPAD) as usize;
        let Some(perm) = self.permission_queue.front_mut() else {
            return InputOutcome::Unchanged;
        };
        if key!('f', CONTROL).matches(key) && perm.has_collapsible_display(perm_content_w) {
            perm.args_expanded = !perm.args_expanded;
            return InputOutcome::Changed;
        }
        match perm.focus {
            PermissionFocus::FollowupInput => {
                if key!('c', CONTROL).matches(key) {
                    return InputOutcome::Action(Action::PermissionCancel);
                }
                match self.prompt.route_enter(key) {
                    EnterOutcome::NewlineInserted => return InputOutcome::Changed,
                    EnterOutcome::Submit => {
                        let text = self.prompt.text().to_string();
                        return InputOutcome::Action(Action::PermissionFollowup(text));
                    }
                    EnterOutcome::PassThrough => {}
                }
                match self.prompt.handle_key(key) {
                    PromptEvent::Edited => InputOutcome::Changed,
                    PromptEvent::Ignored => InputOutcome::Changed,
                }
            }
            PermissionFocus::Options => {
                if key!('c', CONTROL).matches(key) {
                    return InputOutcome::Action(Action::PermissionCancel);
                }
                if let Some(walk) = RowWalk::from_key(key) {
                    perm.active_idx = walk.step(perm.active_idx, perm.options.len());
                    return InputOutcome::Changed;
                }
                let moves = self.vim_mode || key.modifiers.contains(KeyModifiers::CONTROL);
                if (key.code == KeyCode::Char('j') && moves) || key.code == KeyCode::Down {
                    if perm.active_idx + 1 < perm.options.len() {
                        perm.active_idx += 1;
                    }
                    return InputOutcome::Changed;
                }
                if (key.code == KeyCode::Char('k') && moves) || key.code == KeyCode::Up {
                    perm.active_idx = perm.active_idx.saturating_sub(1);
                    return InputOutcome::Changed;
                }
                if key.code == KeyCode::Enter {
                    if let Some(opt) = perm.options.get(perm.active_idx) {
                        return InputOutcome::Action(Action::PermissionSelect(
                            opt.option_id.clone(),
                        ));
                    }
                    return InputOutcome::Changed;
                }
                if let KeyCode::Char(ch @ '1'..='9') = key.code {
                    let idx = (ch as u8 - b'1') as usize;
                    // P152: a digit never picks a broad grant (the global always-approve row or an
                    // "allow always" row). A message that starts with `1` or `2` must not grant beyond this one call;
                    // such a row takes the arrow keys and Enter (the digit only moves the cursor there), or Ctrl+O.
                    if perm.options.get(idx).is_some_and(|option| {
                        is_broad_grant(option)
                            || self.reader_decision.is_some() && idx != perm.active_idx
                    }) {
                        perm.active_idx = idx;
                        return InputOutcome::Changed;
                    }
                    if let Some(opt) = perm.options.get(idx) {
                        return InputOutcome::Action(Action::PermissionSelect(
                            opt.option_id.clone(),
                        ));
                    }
                    return InputOutcome::Changed;
                }
                if key!('o', CONTROL).matches(key) {
                    return InputOutcome::Action(Action::SetYoloMode(!self.session.is_yolo()));
                }
                let is_right = key.code == KeyCode::Right || key.code == KeyCode::Char('>');
                let is_left = key.code == KeyCode::Left || key.code == KeyCode::Char('<');
                if (is_right || is_left) && perm.has_adjustable_scope() {
                    if let Some(ref mut scope) = perm.mcp_scope {
                        if is_left && scope.server_prefix.is_some() {
                            scope.selected = crate::views::permission_view::McpScope::Server;
                        } else if is_right {
                            scope.selected = crate::views::permission_view::McpScope::Tool;
                        }
                        let on_scoped_row = perm
                            .options
                            .get(perm.active_idx)
                            .is_some_and(|o| perm.is_scoped_option(o));
                        if !on_scoped_row && let Some(idx) = perm.scoped_allow_row_idx() {
                            perm.active_idx = idx;
                        }
                    } else if let Some(len) = perm
                        .bash_highlights
                        .as_ref()
                        .map(|h| h.highlighted_words.len())
                    {
                        let on_scoped_row = perm
                            .options
                            .get(perm.active_idx)
                            .is_some_and(|o| perm.is_scoped_option(o));
                        if !on_scoped_row && let Some(idx) = perm.scoped_row_jump_idx() {
                            perm.active_idx = idx;
                        }
                        let active_row = perm
                            .options
                            .get(perm.active_idx)
                            .map(|o| o.option_id.0.as_ref());
                        if active_row
                            == Some(crate::views::permission_view::REJECT_ALWAYS_COMMAND_OPTION_ID)
                        {
                            if is_right && perm.bash_deny_selection_count < len {
                                perm.bash_deny_selection_count += 1;
                            } else if is_left && perm.bash_deny_selection_count > 1 {
                                perm.bash_deny_selection_count -= 1;
                            }
                        } else if active_row
                            == Some(crate::views::permission_view::ALLOW_ALWAYS_COMMAND_OPTION_ID)
                        {
                            perm.bash_selection_count = perm.step_persisting_allow_scope(is_right);
                        }
                    }
                    return InputOutcome::Changed;
                }
                let on_reject_once = perm.options.get(perm.active_idx).is_some_and(|o| {
                    o.kind == agent_client_protocol::PermissionOptionKind::RejectOnce
                });
                if key.code == KeyCode::Char('e')
                    && key.modifiers.is_empty()
                    && perm.has_editable_bash_pattern()
                    && !on_reject_once
                    && let Some(idx) = perm.allow_always_command_idx()
                {
                    perm.active_idx = idx;
                    let initial = crate::views::permission_view::preview_command_text(perm);
                    self.permission_pattern_edit = Some(
                        crate::views::permission_view::PatternEditState::new(initial),
                    );
                    perm.focus = PermissionFocus::PatternEdit;
                    // A message that begins with `e` must not save an always-allow pattern: the Enter that ends the run
                    // of keys this one starts is held.
                    let now = self.arrived();
                    self.composer_key_at = Some(now);
                    self.pattern_opened_at = Some(now);
                    return InputOutcome::Changed;
                }
                InputOutcome::Changed
            }
            PermissionFocus::PatternEdit => {
                if key!('c', CONTROL).matches(key) {
                    return InputOutcome::Action(Action::PermissionCancel);
                }
                let Some(edit) = self.permission_pattern_edit.as_mut() else {
                    perm.focus = PermissionFocus::Options;
                    return InputOutcome::Changed;
                };
                if key.code == KeyCode::Enter {
                    if edit
                        .trimmed()
                        .is_some_and(|p| !fuigo_workspace::permission::bash_glob_is_catchall(p))
                        && let Some(opt) = perm
                            .allow_always_command_idx()
                            .and_then(|idx| perm.options.get(idx))
                    {
                        return InputOutcome::Action(Action::PermissionSelect(
                            opt.option_id.clone(),
                        ));
                    }
                    return InputOutcome::Changed;
                }
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    KeyCode::Backspace => edit.backspace(),
                    KeyCode::Delete => edit.delete(),
                    KeyCode::Left => edit.move_left(),
                    KeyCode::Right => edit.move_right(),
                    KeyCode::Home => edit.move_home(),
                    KeyCode::End => edit.move_end(),
                    KeyCode::Char('a') if ctrl => edit.move_home(),
                    KeyCode::Char('e') if ctrl => edit.move_end(),
                    KeyCode::Char('u') if ctrl => edit.clear(),
                    KeyCode::Char(c) if !ctrl && !alt => edit.insert_char(c),
                    _ => {}
                }
                InputOutcome::Changed
            }
        }
    }
    /// Ctrl+Enter is the send-now chord. A card in front owns the keyboard, so the chord is neither an answer nor a way past
    /// the card: it is held with a hint, and Enter alone picks the highlighted choice.
    fn card_swallows_send_now(&mut self, key: &KeyEvent) -> Option<InputOutcome> {
        let is_send_now_chord =
            key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::CONTROL);
        is_send_now_chord.then(|| {
            self.show_toast("Answer the prompt first (Enter picks the highlighted choice)");
            InputOutcome::Changed
        })
    }

    pub(super) fn handle_cancel_turn_key(&mut self, key: &KeyEvent) -> InputOutcome {
        if key.code == KeyCode::Esc {
            return self.handle_card_esc();
        }
        if let Some(outcome) = self.card_swallows_send_now(key) {
            return outcome;
        }
        let ready = self.decision_ready();
        let Some(ctv) = self.cancel_turn_view.as_mut() else {
            return InputOutcome::Unchanged;
        };
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.cancel_trigger_hint = Some(crate::app::actions::CancelTrigger::CtrlC);
            return InputOutcome::Action(Action::CancelTurn);
        }
        if let Some(walk) = RowWalk::from_key(key) {
            ctv.active_idx = walk.step(ctv.active_idx, CancelTurnChoice::ALL.len());
            return InputOutcome::Changed;
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                ctv.active_idx = (ctv.active_idx + 1).min(CancelTurnChoice::ALL.len() - 1);
                InputOutcome::Changed
            }
            KeyCode::Char('k') | KeyCode::Up => {
                ctv.active_idx = ctv.active_idx.saturating_sub(1);
                InputOutcome::Changed
            }
            KeyCode::Enter if ready => {
                let choice = CancelTurnChoice::ALL[ctv.active_idx];
                InputOutcome::Action(Action::CancelTurnChoice(choice))
            }
            KeyCode::Char(c @ '1'..='4') => {
                let idx = (c as usize) - ('1' as usize);
                if self.reader_decision.is_some() && ctv.active_idx != idx {
                    ctv.active_idx = idx;
                    InputOutcome::Changed
                } else if ready {
                    InputOutcome::Action(Action::CancelTurnChoice(CancelTurnChoice::ALL[idx]))
                } else {
                    InputOutcome::Changed
                }
            }
            _ => InputOutcome::Unchanged,
        }
    }
    /// Mouse handler for the cancel-turn panel.
    /// `Moved` moves the cursor onto the pointed row; `Down(Left)` dispatches the row's `CancelTurnChoice`.
    /// All other events are consumed.
    pub(super) fn handle_cancel_turn_mouse(&mut self, mouse: &MouseEvent) -> InputOutcome {
        if self.cancel_turn_view.is_none() {
            return InputOutcome::Unchanged;
        }
        let hit_idx = self
            .cancel_turn_buttons
            .iter()
            .enumerate()
            .find(|(_, rect)| rect.contains((mouse.column, mouse.row).into()))
            .map(|(idx, _)| idx);
        match mouse.kind {
            MouseEventKind::Moved => {
                let Some(idx) = hit_idx else {
                    return InputOutcome::Unchanged;
                };
                if let Some(ctv) = self.cancel_turn_view.as_mut()
                    && ctv.active_idx != idx
                {
                    ctv.active_idx = idx;
                    return InputOutcome::Changed;
                }
                InputOutcome::Unchanged
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(idx) = hit_idx
                    && idx < CancelTurnChoice::ALL.len()
                {
                    if let Some(ctv) = self.cancel_turn_view.as_mut() {
                        ctv.active_idx = idx;
                    }
                    let choice = CancelTurnChoice::ALL[idx];
                    return InputOutcome::Action(Action::CancelTurnChoice(choice));
                }
                InputOutcome::Unchanged
            }
            _ => InputOutcome::Unchanged,
        }
    }
    /// Save the free-text answer the composer is holding and return the card to its answer rows.
    /// A non-blank answer becomes this question's selection, exclusive with an option row (single-select clears it).
    /// A blank answer is dropped along with the mark.
    pub(super) fn commit_question_freeform(&mut self) {
        use crate::views::question_view::{QuestionFocus, QuestionSelection};
        let text = self.prompt.text().to_string();
        let Some(qv) = self.question_view.as_mut() else {
            return;
        };
        let idx = qv.active_tab;
        let has_text = !text.trim().is_empty();
        if let Some(slot) = qv.per_question_freeform.get_mut(idx) {
            *slot = text;
        }
        if let Some(sel) = qv.per_question_freeform_selected.get_mut(idx) {
            *sel = has_text;
        }
        if has_text {
            if let Some(QuestionSelection::Single(sel)) = qv.selections.get_mut(idx) {
                *sel = None;
            }
        } else if let Some(slot) = qv.per_question_freeform.get_mut(idx) {
            slot.clear();
        }
        if !qv.is_feedback_report() {
            qv.focus = QuestionFocus::Navigation;
        }
        self.last_prompt_click_ms = None;
    }
    /// Handle key input when the question view is active.
    ///
    /// Two modes:
    /// - **Navigation**: j/k move the cursor between answers and Tab/Shift+Tab walk the same rows in a loop.
    ///   Space toggles, Enter advances or edits freeform, h/l/[/] cycle questions, 1-9/a-f jump and toggle.
    ///   Esc unselects, Shift-X kills the question tool.
    /// - **InputMode**: all keys go to the prompt widget; Esc exits input mode.
    pub(super) fn handle_question_key(&mut self, key: &KeyEvent) -> InputOutcome {
        use crate::views::question_view::{CursorMotion, QuestionFocus};
        let ready = self.decision_ready();
        if key.code == KeyCode::Esc {
            self.question_burst = None;
            return self.handle_card_esc();
        }
        if let Some(outcome) = self.card_swallows_send_now(key) {
            return outcome;
        }
        let Some(ref mut qv) = self.question_view else {
            return InputOutcome::Unchanged;
        };
        match qv.focus {
            QuestionFocus::InputMode => {
                if !qv.is_feedback_report()
                    && !qv.is_worktree_question()
                    && let Some(outcome) = self.carried_enter_guard(key, false)
                {
                    return outcome;
                }
                let Some(ref mut qv) = self.question_view else {
                    return InputOutcome::Unchanged;
                };
                if key.code == KeyCode::Up
                    && key.modifiers.is_empty()
                    && !qv.is_feedback_report()
                    && !self.prompt.any_dropdown_open()
                    && qv
                        .questions
                        .get(qv.active_tab)
                        .is_some_and(|question| !question.options.is_empty())
                {
                    let width = match self.prompt.textarea_area().width {
                        0 => crate::views::question_view::inline_text_width(
                            self.pane_areas.prompt.width,
                        )
                        .max(1),
                        width => width,
                    };
                    let on_first_row = self
                        .prompt
                        .textarea
                        .cursor_pos_with_state(
                            ratatui::layout::Rect::new(0, 0, width, u16::MAX),
                            Default::default(),
                        )
                        .is_some_and(|(_, row)| row == 0);
                    if on_first_row {
                        self.commit_question_freeform();
                        if let Some(qv) = &mut self.question_view {
                            qv.move_cursor(CursorMotion::Prev);
                        }
                        self.ensure_question_cursor_visible();
                        return InputOutcome::Changed;
                    }
                }
                if key!('f', CONTROL).matches(key) {
                    qv.fullscreen = !qv.fullscreen;
                    return InputOutcome::Changed;
                }
                if key!('c', CONTROL).matches(key) {
                    if qv.is_feedback_report() {
                        return self.clear_feedback_then_dismiss();
                    }
                    qv.focus = QuestionFocus::Navigation;
                    self.last_prompt_click_ms = None;
                    return InputOutcome::Changed;
                }
                if qv.is_feedback_report() && crate::input::key::is_paste_key(key) {
                    let clipboard_text = crate::app::actions::ClipboardTextRead::from_result(
                        crate::clipboard::system_clipboard_read_text(),
                    );
                    return self.handle_paste_key_deferred(clipboard_text);
                }
                match self.prompt.route_enter(key) {
                    EnterOutcome::NewlineInserted => {
                        return InputOutcome::Changed;
                    }
                    EnterOutcome::Submit => {
                        if !ready
                            && self.question_view.as_ref().is_some_and(|qv| {
                                qv.is_feedback_report() || qv.active_tab + 1 >= qv.questions.len()
                            })
                        {
                            return InputOutcome::Changed;
                        }
                        if self.paste_probe_in_flight > 0
                            && self.question_view.as_ref().is_some_and(
                                crate::views::question_view::QuestionViewState::is_feedback_report,
                            )
                        {
                            self.deferred_send =
                                Some(crate::app::agent_view::AgentDeferredSend::SubmitFeedback);
                            return InputOutcome::Changed;
                        }
                        self.commit_question_freeform();
                        if self
                            .question_view
                            .as_ref()
                            .is_some_and(|qv| qv.is_feedback_report())
                        {
                            return self.submit_question_answers(false);
                        }
                        let on_last = self
                            .question_view
                            .as_ref()
                            .is_none_or(|qv| qv.active_tab >= qv.questions.len().saturating_sub(1));
                        if on_last {
                            return self.submit_question_answers(false);
                        }
                        self.swap_question_freeform();
                        if let Some(ref mut qv) = self.question_view {
                            qv.next_question();
                        }
                        self.load_question_freeform();
                        self.ensure_question_cursor_visible();
                        return InputOutcome::Changed;
                    }
                    EnterOutcome::PassThrough => {}
                }
                match self.prompt.handle_key(key) {
                    PromptEvent::Edited => {
                        if let Some(req) = self.prompt.pending_viewer_request.take() {
                            self.open_line_viewer(&req.path, req.initial_range);
                        }
                        InputOutcome::Changed
                    }
                    PromptEvent::Ignored => InputOutcome::Changed,
                }
            }
            QuestionFocus::Navigation => {
                if key!('c', CONTROL).matches(key) {
                    return self.submit_question_answers(true);
                }
                if key!('f', CONTROL).matches(key) {
                    qv.fullscreen = !qv.fullscreen;
                    return InputOutcome::Changed;
                }
                let mut needs_scroll_update = false;
                let mut needs_switch_question: Option<QuestionSwitch> = None;
                if qv.is_on_freeform_row()
                    && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT)
                    && matches!(key.code, KeyCode::Char(c) if c != ' ')
                {
                    let text = qv.activate_freeform_input();
                    self.prompt.set_text_preserving(&text);
                    let _ = self.prompt.handle_key(key);
                    return InputOutcome::Changed;
                }
                if let Some(outcome) = self.question_typing_guard(key) {
                    return outcome;
                }
                let Some(ref mut qv) = self.question_view else {
                    return InputOutcome::Unchanged;
                };
                match key.code {
                    KeyCode::Char('j') | KeyCode::Down
                        if key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL =>
                    {
                        qv.move_cursor(CursorMotion::Next);
                        needs_scroll_update = true;
                    }
                    KeyCode::Char('k') | KeyCode::Up
                        if key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL =>
                    {
                        qv.move_cursor(CursorMotion::Prev);
                        needs_scroll_update = true;
                    }
                    KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
                        qv.move_cursor(CursorMotion::HalfPageDown);
                        needs_scroll_update = true;
                    }
                    KeyCode::Char('u') if key.modifiers == KeyModifiers::CONTROL => {
                        qv.move_cursor(CursorMotion::HalfPageUp);
                        needs_scroll_update = true;
                    }
                    KeyCode::PageDown => {
                        qv.move_cursor(CursorMotion::PageDown);
                        needs_scroll_update = true;
                    }
                    KeyCode::PageUp => {
                        qv.move_cursor(CursorMotion::PageUp);
                        needs_scroll_update = true;
                    }
                    KeyCode::Char('g') if key.modifiers.is_empty() => {
                        qv.move_cursor(CursorMotion::First);
                        needs_scroll_update = true;
                    }
                    KeyCode::Char('G') if key.modifiers == KeyModifiers::SHIFT => {
                        qv.move_cursor(CursorMotion::Last);
                        needs_scroll_update = true;
                    }
                    KeyCode::Char(' ') => {
                        if qv.is_on_freeform_row() {
                            let text = qv.activate_freeform_input();
                            self.prompt.set_text_preserving(&text);
                        } else {
                            let active = qv.active_tab;
                            let cursor = qv.cursor();
                            qv.toggle_option(active, cursor);
                            if matches!(
                                qv.selections.get(active),
                                Some(crate::views::question_view::QuestionSelection::Single(
                                    Some(_)
                                ))
                            ) && let Some(sel) =
                                qv.per_question_freeform_selected.get_mut(active)
                            {
                                *sel = false;
                            }
                        }
                    }
                    KeyCode::Enter => {
                        if qv.is_on_freeform_row() {
                            let text = qv.activate_freeform_input();
                            self.prompt.set_text_preserving(&text);
                        } else {
                            let cursor = qv.cursor();
                            let active = qv.active_tab;
                            if !ready && active + 1 >= qv.questions.len() {
                                return InputOutcome::Changed;
                            }
                            qv.select_option(active, cursor);
                            if let Some(sel) = qv.per_question_freeform_selected.get_mut(active) {
                                *sel = false;
                            }
                            let last = qv.questions.len().saturating_sub(1);
                            if qv.active_tab < last {
                                needs_switch_question = Some(QuestionSwitch::Next);
                            } else {
                                return self.submit_question_answers(false);
                            }
                        }
                    }
                    KeyCode::Char('z') if key.modifiers.is_empty() => {
                        if !qv.no_freeform {
                            let freeform_idx = qv.total_items(qv.active_tab).saturating_sub(1);
                            qv.set_cursor(freeform_idx);
                            let text = qv.activate_freeform_input();
                            self.prompt.set_text_preserving(&text);
                        }
                    }
                    KeyCode::Char('l') | KeyCode::Char(']') | KeyCode::Right
                        if key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL =>
                    {
                        if qv.questions.len() > 1 {
                            needs_switch_question = Some(QuestionSwitch::Next);
                        }
                    }
                    KeyCode::Char('h') | KeyCode::Char('[') | KeyCode::Left
                        if key.modifiers.is_empty() || key.modifiers == KeyModifiers::CONTROL =>
                    {
                        if qv.questions.len() > 1 {
                            needs_switch_question = Some(QuestionSwitch::Prev);
                        }
                    }
                    KeyCode::Char(c)
                        if key.modifiers.is_empty()
                            && crate::views::question_view::option_index_for_key(c).is_some() =>
                    {
                        let idx = crate::views::question_view::option_index_for_key(c).unwrap();
                        let active = qv.active_tab;
                        let opt_count = qv
                            .questions
                            .get(active)
                            .map(|q| q.options.len())
                            .unwrap_or(0);
                        if idx < opt_count && c.is_ascii_alphabetic() {
                            // A letter may begin a sentence, so it only moves the cursor; Enter picks the option.
                            qv.set_cursor(idx);
                            needs_scroll_update = true;
                        } else if idx < opt_count {
                            if self.reader_decision.is_some()
                                && active + 1 >= qv.questions.len()
                                && (!ready || qv.cursor() != idx)
                            {
                                qv.set_cursor(idx);
                                self.ensure_question_cursor_visible();
                                return InputOutcome::Changed;
                            }
                            qv.set_cursor(idx);
                            qv.select_option(active, idx);
                            if let Some(sel) = qv.per_question_freeform_selected.get_mut(active) {
                                *sel = false;
                            }
                            let last = qv.questions.len().saturating_sub(1);
                            if qv.active_tab < last {
                                needs_switch_question = Some(QuestionSwitch::Next);
                            } else {
                                return self.submit_question_answers(false);
                            }
                        } else if !qv.no_freeform
                            && key.modifiers.is_empty()
                            && qv.is_worktree_question()
                        {
                            // P152: on the worktree questions a letter that names no option starts the typed answer.
                            let freeform_idx = qv.total_items(qv.active_tab).saturating_sub(1);
                            qv.set_cursor(freeform_idx);
                            let text = qv.activate_freeform_input();
                            self.prompt.set_text_preserving(&text);
                            let _ = self.prompt.handle_key(key);
                            return InputOutcome::Changed;
                        }
                    }
                    KeyCode::Char('y')
                        if key.modifiers.is_empty() && !qv.is_worktree_question() =>
                    {
                        if !qv.is_prompt_blocked() && !qv.is_on_freeform_row() {
                            let cursor = qv.cursor();
                            let active = qv.active_tab;
                            if let Some(question) = qv.questions.get(active)
                                && let Some(option) = question.options.get(cursor)
                            {
                                let mut text =
                                    crate::views::question_view::normalize_label(&option.label);
                                if !option.description.is_empty() {
                                    text.push('\n');
                                    text.push_str(&option.description);
                                }
                                self.copy_to_clipboard(&text);
                            }
                        }
                    }
                    KeyCode::Tab | KeyCode::BackTab => {
                        if let Some(walk) = RowWalk::from_key(key) {
                            needs_scroll_update = true;
                            qv.walk_cursor(walk);
                        }
                    }
                    KeyCode::Char('X') if key.modifiers == KeyModifiers::SHIFT => {
                        return self.submit_question_answers(true);
                    }
                    // P152 (e2e lane M #3): on the /fork and new-session worktree questions any other printable key
                    // starts the typed answer, so a typed `no` is an answer instead of being swallowed and leaving the
                    // following Enter to take the focused "Yes".
                    KeyCode::Char(_)
                        if !qv.no_freeform
                            && qv.is_worktree_question()
                            && (key.modifiers.is_empty()
                                || key.modifiers == KeyModifiers::SHIFT) =>
                    {
                        let freeform_idx = qv.total_items(qv.active_tab).saturating_sub(1);
                        qv.set_cursor(freeform_idx);
                        let text = qv.activate_freeform_input();
                        self.prompt.set_text_preserving(&text);
                        let _ = self.prompt.handle_key(key);
                        return InputOutcome::Changed;
                    }
                    _ => {}
                }
                if let Some(switch) = needs_switch_question {
                    self.last_question_click = None;
                    self.swap_question_freeform();
                    if let Some(ref mut qv) = self.question_view {
                        match switch {
                            QuestionSwitch::Next => qv.next_question(),
                            QuestionSwitch::Prev => qv.prev_question(),
                        }
                    }
                    self.load_question_freeform();
                    needs_scroll_update = true;
                }
                if needs_scroll_update {
                    self.ensure_question_cursor_visible();
                }
                InputOutcome::Changed
            }
        }
    }
    /// W-TUI-54: the typing guard on a question card's answer rows. One deliberate key picks or moves; a key typed right
    /// after another, or after a composer key, is text for the typed answer, and the Enter that ends such a run is held.
    fn question_typing_guard(&mut self, key: &KeyEvent) -> Option<InputOutcome> {
        let now = self.arrived();
        let burst = self
            .question_burst
            .take()
            .filter(|b| now.saturating_duration_since(b.at) < PERMISSION_TYPING_WINDOW);
        let qv = self.question_view.as_ref()?;
        // The worktree questions answer a command the user just sent, so its Enter does not count as typing.
        let carried = self.recently_typed(now);
        let no_freeform = qv.no_freeform;
        let picks = |c| {
            crate::views::question_view::option_index_for_key(c)
                .zip(qv.questions.get(qv.active_tab))
                .is_some_and(|(idx, q)| idx < q.options.len())
        };
        let last = match &burst {
            Some(b) => Some(b.last),
            None => carried.then_some(QuestionKey::Letter),
        };
        match key.code {
            KeyCode::Char(c)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                let kind = match c {
                    'j' | 'k' | 'h' | 'l' | 'g' | 'G' | '[' | ']' | 'y' | ' ' => QuestionKey::Move,
                    c if c.is_ascii_digit() => QuestionKey::Digit,
                    _ => QuestionKey::Letter,
                };
                let mut typed = burst.map(|b| b.typed).unwrap_or_default();
                if last
                    .is_none_or(|last| last != QuestionKey::Letter && kind != QuestionKey::Letter)
                {
                    if !picks(c) || c.is_ascii_alphabetic() {
                        typed.push(c);
                    }
                    self.question_burst = Some(QuestionBurst {
                        at: now,
                        last: kind,
                        typed,
                    });
                    return None;
                }
                if no_freeform {
                    self.question_burst = Some(QuestionBurst {
                        at: now,
                        last: QuestionKey::Letter,
                        typed: String::new(),
                    });
                    self.show_toast(QUESTION_TYPING_HELD_NOTICE);
                    return Some(InputOutcome::Changed);
                }
                self.open_typed_answer();
                if carried {
                    self.composer_key_at = Some(now);
                }
                for c in typed.chars() {
                    let _ = self
                        .prompt
                        .handle_key(&KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                }
                let _ = self.prompt.handle_key(key);
                Some(InputOutcome::Changed)
            }
            KeyCode::Enter if last.is_some_and(|last| last != QuestionKey::Move) => {
                self.composer_key_at = None;
                self.show_toast(QUESTION_TYPING_HELD_NOTICE);
                Some(InputOutcome::Changed)
            }
            _ => None,
        }
    }
    /// Put the cursor on the question's typed-answer row and hand the keyboard to its text field.
    pub(super) fn open_typed_answer(&mut self) {
        let Some(qv) = self.question_view.as_mut().filter(|qv| !qv.no_freeform) else {
            return;
        };
        qv.set_cursor(qv.total_items(qv.active_tab).saturating_sub(1));
        let text = qv.activate_freeform_input();
        self.prompt.set_text_preserving(&text);
    }
    /// The feedback pane has no navigation to return to, so it follows the composer: clear the report, then dismiss once it is empty.
    fn clear_feedback_then_dismiss(&mut self) -> InputOutcome {
        if self.prompt.text().trim().is_empty() {
            return self.submit_question_answers(true);
        }
        self.prompt.set_text("");
        self.commit_question_freeform();
        InputOutcome::Changed
    }
    /// Handle mouse events when the question view is active.
    ///
    /// Scroll wheel scrolls the options list. Clicks on option rows move the cursor and toggle or select.
    /// Everything else is consumed (modal-ish).
    pub(super) fn handle_question_mouse(&mut self, mouse: &MouseEvent) -> InputOutcome {
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
            for &(key_ch, rect) in &self.question_nav_buttons {
                if rect.contains((mouse.column, mouse.row).into()) {
                    if self.question_view.as_ref().is_some_and(|qv| {
                        qv.focus == crate::views::question_view::QuestionFocus::InputMode
                    }) {
                        self.commit_question_freeform();
                    }
                    let key_event = KeyEvent::new(
                        if key_ch == '\n' {
                            KeyCode::Enter
                        } else {
                            KeyCode::Char(key_ch)
                        },
                        KeyModifiers::NONE,
                    );
                    return self.handle_question_key(&key_event);
                }
            }
        }
        let Some(ref mut qv) = self.question_view else {
            return InputOutcome::Changed;
        };
        match mouse.kind {
            MouseEventKind::Moved => {
                let item = self.question_item_at(mouse.column, mouse.row);
                let btn = self
                    .question_nav_buttons
                    .iter()
                    .find(|(_, rect)| rect.contains((mouse.column, mouse.row).into()))
                    .map(|(ch, _)| *ch);
                let changed =
                    item != self.hovered_question_item || btn != self.hovered_question_button;
                self.hovered_question_item = item;
                self.hovered_question_button = btn;
                if changed {
                    InputOutcome::Changed
                } else {
                    InputOutcome::Unchanged
                }
            }
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta: i32 = if matches!(mouse.kind, MouseEventKind::ScrollDown) {
                    1
                } else {
                    -1
                };
                let over_inline = qv.focus == crate::views::question_view::QuestionFocus::InputMode
                    && self
                        .inline_prompt_area
                        .is_some_and(|r| r.contains((mouse.column, mouse.row).into()));
                if over_inline {
                    let event = MouseEvent {
                        kind: mouse.kind,
                        column: mouse.column,
                        row: mouse.row,
                        modifiers: mouse.modifiers,
                    };
                    let _ = self.prompt.handle_mouse(&event);
                } else if let Some((scroll_top, scroll_bottom)) = self.question_scroll_region
                    && mouse.row >= scroll_top
                    && mouse.row < scroll_bottom
                {
                    self.apply_question_scroll(delta);
                }
                InputOutcome::Changed
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.last_click = None;
                self.last_text_click = None;
                self.pending_scrollback_click = None;
                if self
                    .hit_question_scrollbar
                    .contains(mouse.column, mouse.row)
                {
                    self.question_scrollbar_dragging = true;
                    self.apply_question_scrollbar_click(mouse.row);
                    return InputOutcome::Changed;
                }
                if self.question_view.as_ref().is_some_and(|q| {
                    q.focus == crate::views::question_view::QuestionFocus::InputMode
                }) {
                    if self
                        .prompt
                        .textarea_area()
                        .contains((mouse.column, mouse.row).into())
                    {
                        let _ = self.prompt.handle_mouse(mouse);
                        if self.prompt_click_is_double()
                            && self.prompt.expand_paste_element_at_cursor()
                        {
                            self.prompt.refresh_slash(&self.session.models);
                        }
                        return InputOutcome::Changed;
                    }
                    self.commit_question_freeform();
                }
                let Some(qv) = self.question_view.as_mut() else {
                    return InputOutcome::Changed;
                };
                let prompt_area = self.pane_areas.prompt;
                let footer_h = 3u16;
                let question_area_bottom =
                    prompt_area.y + prompt_area.height.saturating_sub(footer_h);
                let sticky_freeform_y = question_area_bottom.saturating_sub(1);
                let on_sticky_freeform = !qv.no_freeform
                    && qv.focus != crate::views::question_view::QuestionFocus::InputMode
                    && mouse.row == sticky_freeform_y
                    && mouse.column >= prompt_area.x
                    && mouse.column < prompt_area.x + prompt_area.width;
                if on_sticky_freeform {
                    let freeform_idx = qv
                        .questions
                        .get(qv.active_tab)
                        .map(|q| q.options.len())
                        .unwrap_or(0);
                    let active_tab = qv.active_tab;
                    qv.set_cursor(freeform_idx);
                    let was_selected = qv
                        .per_question_freeform_selected
                        .get(active_tab)
                        .copied()
                        .unwrap_or(false);
                    if was_selected {
                        if let Some(sel) = qv.per_question_freeform_selected.get_mut(active_tab) {
                            *sel = false;
                        }
                    } else {
                        if let Some(sel) = qv.per_question_freeform_selected.get_mut(active_tab) {
                            *sel = true;
                        }
                        if let Some(crate::views::question_view::QuestionSelection::Single(sel)) =
                            qv.selections.get_mut(active_tab)
                        {
                            *sel = None;
                        }
                        let text = qv
                            .per_question_freeform
                            .get(active_tab)
                            .cloned()
                            .unwrap_or_default();
                        self.prompt.set_text_preserving(&text);
                        qv.focus = crate::views::question_view::QuestionFocus::InputMode;
                    }
                    return InputOutcome::Changed;
                }
                let hit_idx = qv.questions.get(qv.active_tab).and_then(|question| {
                    let content_w = prompt_area.width.saturating_sub(QUESTION_VIEW_HPAD) as usize;
                    let scroll = qv
                        .per_question_scroll
                        .get(qv.active_tab)
                        .copied()
                        .unwrap_or(0);
                    crate::views::question_view::item_index_at_screen_row(
                        question,
                        prompt_area,
                        content_w,
                        scroll,
                        mouse.row,
                        qv.focused_preview(),
                        qv.fullscreen,
                        qv.cached_desc_cap,
                        qv.cached_preview_cap,
                        qv.cursor(),
                    )
                });
                let option_count = qv
                    .questions
                    .get(qv.active_tab)
                    .map(|question| question.options.len());
                if let Some((idx, option_count)) = hit_idx.zip(option_count) {
                    if qv.no_freeform && idx >= option_count {
                        return InputOutcome::Changed;
                    }
                    let active_tab = qv.active_tab;
                    qv.set_cursor(idx);
                    if idx < option_count {
                        let now = Instant::now();
                        let is_double_click =
                            self.last_question_click.is_some_and(|(t, prev_idx)| {
                                prev_idx == idx
                                    && now.duration_since(t).as_millis() < MULTI_CLICK_TIMEOUT_MS
                            });
                        if is_double_click {
                            self.last_question_click = None;
                            qv.select_option(active_tab, idx);
                            if let Some(sel) = qv.per_question_freeform_selected.get_mut(active_tab)
                            {
                                *sel = false;
                            }
                            let last = qv.questions.len().saturating_sub(1);
                            if qv.active_tab < last {
                                self.swap_question_freeform();
                                if let Some(ref mut qv) = self.question_view {
                                    qv.next_question();
                                }
                                self.load_question_freeform();
                                self.ensure_question_cursor_visible();
                                return InputOutcome::Changed;
                            } else {
                                return self.submit_question_answers(false);
                            }
                        }
                        self.last_question_click = Some((now, idx));
                        qv.toggle_option(active_tab, idx);
                        if matches!(
                            qv.selections.get(active_tab),
                            Some(crate::views::question_view::QuestionSelection::Single(
                                Some(_)
                            ))
                        ) && let Some(sel) =
                            qv.per_question_freeform_selected.get_mut(active_tab)
                        {
                            *sel = false;
                        }
                    } else {
                        self.last_question_click = None;
                        use crate::views::question_view::QuestionFocus;
                        let tab = qv.active_tab;
                        let text = qv
                            .per_question_freeform
                            .get(tab)
                            .cloned()
                            .unwrap_or_default();
                        self.prompt.set_text_preserving(&text);
                        qv.focus = QuestionFocus::InputMode;
                    }
                }
                InputOutcome::Changed
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.question_scrollbar_dragging {
                    self.apply_question_scrollbar_click(mouse.row);
                } else if qv.focus == crate::views::question_view::QuestionFocus::InputMode {
                    let _ = self.prompt.handle_mouse(mouse);
                }
                InputOutcome::Changed
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.question_scrollbar_dragging = false;
                if qv.focus == crate::views::question_view::QuestionFocus::InputMode {
                    let _ = self.prompt.handle_mouse(mouse);
                }
                InputOutcome::Changed
            }
            _ => InputOutcome::Changed,
        }
    }
    /// Apply a scroll delta to the question view options.
    pub(super) fn apply_question_scroll(&mut self, delta: i32) {
        let Some(ref mut qv) = self.question_view else {
            return;
        };
        let Some(question) = qv.questions.get(qv.active_tab) else {
            return;
        };
        let content_w = self
            .pane_areas
            .prompt
            .width
            .saturating_sub(QUESTION_VIEW_HPAD) as usize;
        let visible_h = question_visible_h(
            self.question_scroll_region,
            self.pane_areas.prompt.height,
            question,
            content_w,
            qv.focused_preview(),
            qv.fullscreen,
            qv.cached_desc_cap,
            qv.cached_preview_cap,
            1 - qv.phantom_freeform_h(),
        );
        let current_scroll = qv
            .per_question_scroll
            .get(qv.active_tab)
            .copied()
            .unwrap_or(0);
        let new_scroll = crate::views::question_view::scroll_offset_for_item_delta(
            question,
            content_w,
            current_scroll,
            delta,
            visible_h,
            qv.cursor(),
            qv.phantom_freeform_h(),
        );
        if let Some(s) = qv.per_question_scroll.get_mut(qv.active_tab) {
            *s = new_scroll;
        }
    }
    /// Apply a scrollbar click/drag at the given screen row for the question view.
    ///
    /// Uses [`scrollbar_click_to_offset`] (same math as `list_pane` and the scrollback scrollbar) so click/drag is the exact inverse of the thumb.
    fn apply_question_scrollbar_click(&mut self, screen_y: u16) {
        use crate::render::scrollbar::{ScrollbarClickResult, scrollbar_click_to_offset};
        let Some(sb) = self.hit_question_scrollbar.rect else {
            return;
        };
        if sb.height == 0 {
            return;
        }
        let content_w = self
            .pane_areas
            .prompt
            .width
            .saturating_sub(QUESTION_VIEW_HPAD) as usize;
        let Some(ref mut qv) = self.question_view else {
            return;
        };
        let Some(question) = qv.questions.get(qv.active_tab) else {
            return;
        };
        let total_h =
            crate::views::question_view::total_options_height(question, content_w, qv.cursor())
                .saturating_sub(qv.phantom_freeform_h());
        let visible_h = question_visible_h(
            self.question_scroll_region,
            self.pane_areas.prompt.height,
            question,
            content_w,
            qv.focused_preview(),
            qv.fullscreen,
            qv.cached_desc_cap,
            qv.cached_preview_cap,
            1 - qv.phantom_freeform_h(),
        );
        let cell_index = screen_y.saturating_sub(sb.y);
        let result = scrollbar_click_to_offset(cell_index, sb.height, total_h, visible_h);
        let max_scroll = total_h.saturating_sub(visible_h);
        if let Some(s) = qv.per_question_scroll.get_mut(qv.active_tab) {
            match result {
                ScrollbarClickResult::Top => *s = 0,
                ScrollbarClickResult::Bottom => *s = max_scroll,
                ScrollbarClickResult::Offset(offset) => {
                    *s = (offset as u16).min(max_scroll);
                }
            }
        }
    }
    fn ensure_question_cursor_visible(&mut self) {
        let content_w = self
            .pane_areas
            .prompt
            .width
            .saturating_sub(QUESTION_VIEW_HPAD) as usize;
        let Some(ref mut qv) = self.question_view else {
            return;
        };
        let Some(question) = qv.questions.get(qv.active_tab) else {
            return;
        };
        let visible_h = question_visible_h(
            self.question_scroll_region,
            self.pane_areas.prompt.height,
            question,
            content_w,
            qv.focused_preview(),
            qv.fullscreen,
            qv.cached_desc_cap,
            qv.cached_preview_cap,
            1 - qv.phantom_freeform_h(),
        );
        qv.ensure_cursor_visible(visible_h, content_w);
    }
    fn question_item_at(&self, col: u16, row: u16) -> Option<usize> {
        let qv = self.question_view.as_ref()?;
        let prompt_area = self.pane_areas.prompt;
        if prompt_area.area() == 0 || !prompt_area.contains((col, row).into()) {
            return None;
        }
        let question = qv.questions.get(qv.active_tab)?;
        let content_w = prompt_area.width.saturating_sub(QUESTION_VIEW_HPAD) as usize;
        let scroll = qv
            .per_question_scroll
            .get(qv.active_tab)
            .copied()
            .unwrap_or(0);
        if let Some((scroll_top, scroll_bottom)) = self.question_scroll_region {
            if row >= scroll_top && row < scroll_bottom {
                let visual_line = (row - scroll_top) + scroll;
                let options_only_h: u16 = crate::views::question_view::total_options_height(
                    question,
                    content_w,
                    qv.cursor(),
                )
                .saturating_sub(1);
                if visual_line >= options_only_h {
                    return None;
                }
                return Some(crate::views::question_view::item_index_at_visual_line(
                    question,
                    content_w,
                    visual_line,
                    qv.cursor(),
                ));
            }
            let is_input_mode = qv.focus == crate::views::question_view::QuestionFocus::InputMode;
            if !is_input_mode && !qv.no_freeform && row == scroll_bottom {
                return Some(question.options.len());
            }
            return None;
        }
        crate::views::question_view::item_index_at_screen_row(
            question,
            prompt_area,
            content_w,
            scroll,
            row,
            qv.focused_preview(),
            qv.fullscreen,
            qv.cached_desc_cap,
            qv.cached_preview_cap,
            qv.cursor(),
        )
        .filter(|&idx| !qv.no_freeform || idx < question.options.len())
    }
    /// Save the current prompt text into `per_question_freeform[active_tab]` and load the text for the new `active_tab` into the prompt widget.
    /// Call this before changing `active_tab`.
    fn swap_question_freeform(&mut self) {
        let Some(ref mut qv) = self.question_view else {
            return;
        };
        let old = qv.active_tab;
        if let Some(slot) = qv.per_question_freeform.get_mut(old) {
            *slot = self.prompt.text().to_string();
        }
    }
    /// Load the freeform text for the current `active_tab` into the prompt.
    /// Call this after changing `active_tab`.
    fn load_question_freeform(&mut self) {
        let Some(ref qv) = self.question_view else {
            return;
        };
        let new_text = qv
            .per_question_freeform
            .get(qv.active_tab)
            .map(|s| s.as_str())
            .unwrap_or("");
        self.prompt.set_text_preserving(new_text);
    }
    /// Dismiss (hide) the question view without submitting answers.
    ///
    /// Restores the original prompt text that was stashed when the question
    /// view opened, so typed "additional context" doesn't leak into the
    /// main prompt. Also clears any stashed (tab-hidden) question view.
    fn dismiss_question_view(&mut self) -> InputOutcome {
        if self.question_view.as_ref().is_some_and(|qv| {
            matches!(
                qv.local_kind,
                Some(crate::views::question_view::LocalQuestionKind::PromptBlocked { .. })
            )
        }) {
            self.show_toast("Your prompt is blocked — choose Edit, Resend, or Discard");
            return InputOutcome::Changed;
        }
        let follows_skip_submit = self.question_view.as_ref().is_some_and(|qv| {
            matches!(
                qv.local_kind,
                Some(crate::views::question_view::LocalQuestionKind::DoctorFix { .. })
                    | Some(crate::views::question_view::LocalQuestionKind::FeedbackTrace { .. })
            )
        });
        if follows_skip_submit {
            return self.submit_question_answers(true);
        }
        if let Some(qv) = self.question_view.take() {
            self.record_question_pause(&qv);
            self.restore_card_prompt(qv.stashed_prompt);
        }
        self.cleanup_question_state();
        if self.question_view.is_none() {
            crate::app::turn_completion::reopen_blocked_card_if_held(self);
        }
        InputOutcome::Changed
    }
    /// Retract an interaction modal (permission, question, or plan approval) that another connected client already resolved.
    ///
    /// In a shared (leader-hosted) session the agent broadcasts the interactive reverse-request to every pane and resolves first-answer-wins.
    /// When any pane answers, the agent broadcasts `InteractionResolved{tool_call_id}` and every other pane calls this to drop its copy.
    /// Returns `true` if a modal was dismissed (so the caller redraws).
    /// Idempotent: a `tool_call_id` this pane isn't showing is a silent no-op, including on the pane that answered.
    /// The answering pane already cleared its own modal locally.
    /// Dropping a dismissed modal's `response_tx` is harmless: the agent has already resolved, so any late response is ignored by its gateway.
    pub(crate) fn dismiss_resolved_interaction(&mut self, tool_call_id: &str) -> bool {
        if self
            .question_view
            .as_ref()
            .is_some_and(|qv| qv.tool_call_id == tool_call_id)
        {
            let _ = self.dismiss_question_view();
            return true;
        }
        if let Some(ev) = self.elicitation_view.as_ref()
            && ev.tool_call_id == tool_call_id
        {
            if ev.is_url_waiting() {
                return false;
            }
            if let Some(mut ev) = self.take_unanswered_elicitation(
                crate::app::agent_view::UnansweredElicitation::ClosedElsewhere,
            ) {
                let _ = ev.take_response_tx();
                self.restore_elicitation_prompt(ev.stashed_prompt);
            }
            return true;
        }
        if self
            .pending_elicitation
            .as_ref()
            .is_some_and(|(req, _)| req.tool_call_id == tool_call_id)
        {
            if let Some((_, tx)) = self.pending_elicitation.take() {
                drop(tx);
            }
            return true;
        }
        if let Some(at) = self
            .queued_elicitations
            .iter()
            .position(|(req, _)| req.tool_call_id == tool_call_id)
        {
            drop(self.queued_elicitations.remove(at));
            return true;
        }
        if self
            .parked_plan_request
            .as_ref()
            .is_some_and(|parked| parked.tool_call_id == tool_call_id)
        {
            self.drop_parked_plan_request();
            return true;
        }
        if self
            .plan_approval_view
            .as_ref()
            .is_some_and(|pav| pav.tool_call_id == tool_call_id)
        {
            let mut pav = self
                .plan_approval_view
                .take()
                .expect("plan_approval_view is Some (just checked)");
            pav.send_stale_cancel();
            self.latest_inline_plan_content = None;
            self.plan_next_comment_id = pav.next_comment_id;
            self.prompt.restore(pav.stashed_prompt);
            self.line_viewer = None;
            self.casual_commenting_range = None;
            self.casual_editing_comment_id = None;
            return true;
        }
        if let Some(pos) = self
            .permission_queue
            .iter()
            .position(|p| p.request.request.tool_call.tool_call_id.0.as_ref() == tool_call_id)
        {
            let was_front = pos == 0;
            let _ = self.permission_queue.remove(pos);
            if was_front {
                super::dispatch::resolve_permission_queue_transition(self);
            }
            return true;
        }
        false
    }
    /// Test-only access to [`submit_question_answers`] so dispatch tests can verify the full submit/cancel pipeline for local questions.
    /// That covers `prompt.restore` and `cleanup_question_state`, not just the inner `translate_local_submit` shim.
    #[cfg(test)]
    pub(crate) fn submit_question_answers_for_test(&mut self, skipped: bool) -> InputOutcome {
        self.submit_question_answers(skipped)
    }
    #[cfg(test)]
    pub(crate) fn handle_question_key_for_test(&mut self, key: &KeyEvent) -> InputOutcome {
        self.handle_question_key(key)
    }
    #[cfg(test)]
    pub(crate) fn handle_question_mouse_for_test(&mut self, mouse: &MouseEvent) -> InputOutcome {
        self.handle_question_mouse(mouse)
    }
    /// Give back the draft a card displaced when it opened.
    ///
    /// Permission open: write into `permission_stashed_prompt`.
    /// Question open: write into its stash, because the question owns the live composer as freeform and its close puts the stash back.
    /// Writing through would first clobber the freeform and then be clobbered by the question's own restore.
    /// Otherwise restore the live composer.
    /// Restoring plan freeform while approval is parked is deliberate; the session draft is already on `plan_approval_view.stashed_prompt`.
    pub(crate) fn restore_card_prompt(
        &mut self,
        stashed: crate::views::prompt_widget::StashedPrompt,
    ) {
        if self.permission_stashed_prompt.is_some() {
            self.permission_stashed_prompt = Some(stashed);
        } else if let Some(qv) = self.question_view.as_mut() {
            qv.stashed_prompt = stashed;
        } else {
            self.prompt.restore(stashed);
        }
    }
    /// Close out the `/feedback` report pane: Enter advances to the trace question (when offered) or sends, Esc drops the report.
    fn submit_feedback_pane(
        &mut self,
        mut qv: crate::views::question_view::QuestionViewState,
        skipped: bool,
    ) -> InputOutcome {
        let report = qv.feedback_report();
        if !skipped && report.is_empty() && self.prompt.images.is_empty() {
            crate::unified_log::info(
                "feedback.submit",
                None,
                Some(serde_json::json!({"branch": "empty"})),
            );
            let freeform = qv.activate_freeform_input();
            self.prompt.set_text_preserving(&freeform);
            self.question_view = Some(qv);
            return InputOutcome::Changed;
        }
        if !skipped && qv.feedback_offer_trace {
            let images = self.prompt.drain_images();
            crate::unified_log::info(
                "feedback.submit",
                None,
                Some(serde_json::json!({
                    "branch": "trace_question",
                    "chars": report.chars().count(),
                    "images": images.len(),
                })),
            );
            fuigo_telemetry::session_ctx::log_event(
                fuigo_telemetry::events::FeedbackTraceCardShown {
                    reenables_sharing: qv.feedback_offer_reenables_sharing,
                },
            );
            qv.begin_feedback_trace_stage(report, images);
            self.prompt.set_text_preserving("");
            self.question_view = Some(qv);
            return InputOutcome::Changed;
        }
        let images = if skipped {
            Vec::new()
        } else {
            self.prompt.drain_images()
        };
        crate::unified_log::info(
            "feedback.submit",
            None,
            Some(serde_json::json!({
                "branch": "send",
                "skipped": skipped,
                "chars": report.chars().count(),
                "images": images.len(),
            })),
        );
        self.record_question_pause(&qv);
        self.restore_card_prompt(qv.stashed_prompt);
        self.cleanup_question_state();
        if self.question_view.is_none() {
            crate::app::turn_completion::reopen_blocked_card_if_held(self);
        }
        if skipped {
            return InputOutcome::Changed;
        }
        InputOutcome::Action(Action::SendFeedback {
            text: report,
            images: images.into(),
            trace: None,
        })
    }
    pub(super) fn submit_question_answers(&mut self, skipped: bool) -> InputOutcome {
        use fuigo_tools::implementations::fuigo_build::ask_user_question::AskUserQuestionExtResponse;
        self.swap_question_freeform();
        let Some(mut qv) = self.question_view.take() else {
            return InputOutcome::Changed;
        };
        if qv.is_feedback_report() {
            return self.submit_feedback_pane(qv, skipped);
        }
        self.record_question_pause(&qv);
        if let Some(kind) = qv.local_kind.take() {
            use crate::views::question_view::LocalQuestionKind;
            let answered_blocked_card = matches!(kind, LocalQuestionKind::PromptBlocked { .. });
            let outcome = match (skipped, kind) {
                (true, kind @ LocalQuestionKind::PromptBlocked { .. }) => {
                    qv.local_kind = Some(kind);
                    self.question_view = Some(qv);
                    self.show_toast("Your prompt is blocked — choose Edit, Resend, or Discard");
                    return InputOutcome::Changed;
                }
                (true, LocalQuestionKind::DoctorFix { target, .. }) => {
                    InputOutcome::Action(Action::DoctorFixCancelled(target))
                }
                (true, LocalQuestionKind::FeedbackTrace { report, images }) => {
                    InputOutcome::Action(Action::SendFeedback {
                        text: report,
                        images,
                        trace: Some(crate::app::actions::FeedbackTraceChoice::NoUpload),
                    })
                }
                (skipped, kind) => translate_local_submit(&qv, kind, skipped),
            };
            self.prompt.restore(qv.stashed_prompt);
            self.cleanup_question_state();
            if !answered_blocked_card && self.question_view.is_none() {
                crate::app::turn_completion::reopen_blocked_card_if_held(self);
            }
            return outcome;
        }
        let response = if skipped {
            AskUserQuestionExtResponse::Cancelled
        } else {
            qv.build_accepted_response()
        };
        qv.send_ext_response(response);
        self.prompt.restore(qv.stashed_prompt);
        self.cleanup_question_state();
        if self.question_view.is_none() {
            crate::app::turn_completion::reopen_blocked_card_if_held(self);
        }
        let action = if skipped {
            "interview_skip"
        } else {
            "interview_submit"
        };
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::PlanSubmit {
            action: action.to_string(),
        });
        InputOutcome::Changed
    }
    /// Map a screen position to a permission option index.
    ///
    /// Uses the prompt area and permission chrome height to determine which
    /// option row the mouse is over. Returns `None` if outside the options.
    pub(super) fn permission_item_at(&self, _col: u16, row: u16) -> Option<usize> {
        let perm = self.permission_queue.front()?;
        let prompt_area = self.pane_areas.prompt;
        if prompt_area.area() == 0 {
            return None;
        }
        // The row that was painted there in the last frame, not one worked out from what the card is now
        let y = row.checked_sub(prompt_area.y)?;
        perm.painted_rows
            .iter()
            .find(|(_, _, row_y)| *row_y == y)
            .map(|(idx, _, _)| *idx)
    }
    /// Clean up question-related visual state after the question view is dismissed (submit, cancel, or replacement).
    pub(crate) fn cleanup_question_state(&mut self) {
        if self.deferred_send == Some(crate::app::agent_view::AgentDeferredSend::SubmitFeedback) {
            self.deferred_send = None;
        }
        self.hovered_question_item = None;
        self.question_scrollbar_dragging = false;
        self.hit_question_scrollbar.clear();
        self.inline_prompt_area = None;
        self.last_question_click = None;
        self.last_prompt_click_ms = None;
    }
    /// Answer the active question of this agent's pending `AskUserQuestion` from the dashboard peek panel.
    ///
    /// Mirrors the agent view's own Enter handling but sources the freeform text from the peek (a `freeform` argument) instead of this view's prompt.
    /// `option_idx` selects an option; `None` with non-empty `freeform` records the "Other" free-text answer.
    /// When more questions remain it advances to the next one ([`PeekAnswerOutcome::Advanced`]).
    /// On the last question it builds and sends the accepted ext-response, restores the stashed prompt, and clears question state.
    /// That path returns [`PeekAnswerOutcome::Submitted`].
    /// Only valid for an ext ask (`None` `local_kind`); an empty "Other" or a non-ext question is a [`PeekAnswerOutcome::NoOp`].
    pub(crate) fn dashboard_answer_question(
        &mut self,
        option_idx: Option<usize>,
        freeform: String,
    ) -> PeekAnswerOutcome {
        use crate::views::question_view::QuestionSelection;
        let Some(mut qv) = self.question_view.take() else {
            return PeekAnswerOutcome::NoOp;
        };
        if qv.local_kind.is_some() {
            self.question_view = Some(qv);
            return PeekAnswerOutcome::NoOp;
        }
        let active = qv.active_tab;
        match option_idx {
            Some(idx) => {
                qv.select_option(active, idx);
                if let Some(slot) = qv.per_question_freeform_selected.get_mut(active) {
                    *slot = false;
                }
            }
            None => {
                if freeform.trim().is_empty() {
                    self.question_view = Some(qv);
                    return PeekAnswerOutcome::NoOp;
                }
                if let Some(slot) = qv.per_question_freeform.get_mut(active) {
                    *slot = freeform;
                }
                if let Some(slot) = qv.per_question_freeform_selected.get_mut(active) {
                    *slot = true;
                }
                if let Some(QuestionSelection::Single(sel)) = qv.selections.get_mut(active) {
                    *sel = None;
                }
            }
        }
        if active + 1 < qv.questions.len() {
            qv.next_question();
            self.question_view = Some(qv);
            return PeekAnswerOutcome::Advanced;
        }
        self.record_question_pause(&qv);
        let response = qv.build_accepted_response();
        qv.send_ext_response(response);
        self.prompt.restore(qv.stashed_prompt);
        self.cleanup_question_state();
        if self.question_view.is_none() {
            crate::app::turn_completion::reopen_blocked_card_if_held(self);
        }
        PeekAnswerOutcome::Submitted
    }
}
#[cfg(test)]
mod cancel_turn_mouse_tests {
    use super::*;
    use crate::acp::model_state::ModelState;
    use crate::app::agent::{AgentId, AgentSession, AgentState};
    use crate::app::app_view::InputOutcome;
    use crate::scrollback::state::ScrollbackState;
    use crate::views::modal::{CancelTurnChoice, CancelTurnViewState};
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::layout::Rect;
    fn make_agent() -> AgentView {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        AgentView::new(
            AgentSession {
                id: AgentId(0),
                acp_tx: tx,
                session_id: None,
                models: ModelState::default(),
                state: AgentState::Idle,
                tracker: crate::acp::tracker::AcpUpdateTracker::new(),
                cwd: std::path::PathBuf::from("/tmp"),
                is_worktree: false,
                forked_from: None,
                pending_prompts: std::collections::VecDeque::new(),
                next_queue_id: 0,
                yolo_mode: false,
                auto_mode: false,
                prompt_history: Vec::new(),
                prompt_history_loading: false,
                loading_replay: false,
                restore_degree: None,
                rate_limited: false,
                model_incompatible: false,
                credit_limit_blocked: false,
                free_usage_blocked: false,
                available_commands: Vec::new(),
                available_commands_generation: 0,
                available_tools: None,
                model_switch_pending: false,
                hook_block_hold: false,
                user_model_preference: None,
                deferred_model_switch: None,
                bg_tasks: std::collections::BTreeMap::new(),
                bg_tool_call_to_task: std::collections::HashMap::new(),
                scheduled_tasks: std::collections::HashMap::new(),
                in_flight_prompt: None,
                compact_held_prompt: None,
                current_prompt_id: None,
                created_via_new: false,
            },
            ScrollbackState::new(),
        )
    }
    /// Panel with one synthetic Rect per choice, stacked at y=10.
    fn setup_panel(agent: &mut AgentView) {
        agent.cancel_turn_view = Some(CancelTurnViewState {
            active_idx: 0,
            running_count: 2,
        });
        agent.cancel_turn_buttons.clear();
        for (i, _) in CancelTurnChoice::ALL.iter().enumerate() {
            agent.cancel_turn_buttons.push(Rect {
                x: 5,
                y: 10 + i as u16,
                width: 40,
                height: 1,
            });
        }
    }
    fn down(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: crossterm::event::KeyModifiers::empty(),
        }
    }
    fn moved(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: col,
            row,
            modifiers: crossterm::event::KeyModifiers::empty(),
        }
    }
    #[test]
    fn click_first_row_dispatches_stop_running() {
        let mut agent = make_agent();
        setup_panel(&mut agent);
        let outcome = agent.handle_cancel_turn_mouse(&down(10, 10));
        match outcome {
            InputOutcome::Action(Action::CancelTurnChoice(c)) => {
                assert_eq!(c, CancelTurnChoice::StopRunning);
            }
            other => panic!("expected CancelTurnChoice(StopRunning), got {other:?}"),
        }
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 0);
    }
    #[test]
    fn click_third_row_dispatches_always_stop() {
        let mut agent = make_agent();
        setup_panel(&mut agent);
        let outcome = agent.handle_cancel_turn_mouse(&down(10, 12));
        match outcome {
            InputOutcome::Action(Action::CancelTurnChoice(c)) => {
                assert_eq!(c, CancelTurnChoice::AlwaysStop);
            }
            other => panic!("expected CancelTurnChoice(AlwaysStop), got {other:?}"),
        }
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 2);
    }
    #[test]
    fn click_outside_rows_consumes_event_without_action() {
        let mut agent = make_agent();
        setup_panel(&mut agent);
        let outcome = agent.handle_cancel_turn_mouse(&down(10, 50));
        assert!(matches!(outcome, InputOutcome::Unchanged));
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 0);
    }
    #[test]
    fn hover_moves_cursor_to_pointed_row() {
        let mut agent = make_agent();
        setup_panel(&mut agent);
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 0);
        let outcome = agent.handle_cancel_turn_mouse(&moved(10, 11));
        assert!(matches!(outcome, InputOutcome::Changed));
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 1);
        let outcome = agent.handle_cancel_turn_mouse(&moved(10, 13));
        assert!(matches!(outcome, InputOutcome::Changed));
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 3);
        let outcome = agent.handle_cancel_turn_mouse(&moved(15, 13));
        assert!(matches!(outcome, InputOutcome::Unchanged));
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 3);
        let outcome = agent.handle_cancel_turn_mouse(&moved(10, 50));
        assert!(matches!(outcome, InputOutcome::Unchanged));
        assert_eq!(agent.cancel_turn_view.as_ref().unwrap().active_idx, 3);
    }
    #[test]
    fn mouse_event_ignored_when_panel_closed() {
        let mut agent = make_agent();
        let outcome = agent.handle_cancel_turn_mouse(&down(10, 10));
        assert!(matches!(outcome, InputOutcome::Unchanged));
    }
    #[test]
    fn esc_dismisses_the_panel_without_cancelling_the_turn() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut agent = make_agent();
        agent.session.state = AgentState::TurnRunning;
        setup_panel(&mut agent);
        let outcome =
            agent.handle_cancel_turn_key(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "panel Esc must keep the turn running, got {outcome:?}"
        );
        assert!(agent.cancel_turn_view.is_none());
        assert!(agent.session.state.is_turn_running());
    }
}
#[cfg(test)]
mod permission_mouse_tests {
    use super::test_fixtures::make_agent;
    use super::*;
    use crate::app::app_view::InputOutcome;
    use agent_client_protocol as acp;
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::layout::Rect;
    use std::sync::Arc;
    use std::time::Duration;
    const OPTIONS_START_Y: u16 = 23;
    fn option(id: &str, kind: acp::PermissionOptionKind) -> acp::PermissionOption {
        acp::PermissionOption::new(
            acp::PermissionOptionId::new(Arc::from(id)),
            id.to_string(),
            kind,
        )
    }
    fn setup_permission(agent: &mut AgentView) {
        let mut perm = super::test_fixtures::make_followup_permission_state();
        perm.focus = crate::views::permission_view::PermissionFocus::Options;
        perm.options = vec![
            option("opt-allow-once", acp::PermissionOptionKind::AllowOnce),
            option("opt-allow-always", acp::PermissionOptionKind::AllowAlways),
            option("opt-reject-once", acp::PermissionOptionKind::RejectOnce),
        ];
        agent.permission_queue.push_back(perm);
        let area = Rect::new(0, 20, 80, 10);
        agent.pane_areas.prompt = area;
        crate::views::permission_view::render_permission_view(
            &mut ratatui::buffer::Buffer::empty(area),
            area,
            agent.permission_queue.back_mut().unwrap(),
            "",
            None,
            None,
            &crate::theme::Theme::current(),
            true,
        );
        agent.note_painted_card();
        agent.painted_card.as_mut().unwrap().1 -= Duration::from_secs(2);
        *agent.geometry_at.as_mut().unwrap() -= Duration::from_secs(2);
        assert_eq!(agent.permission_item_at(10, OPTIONS_START_Y), Some(0));
    }
    /// Option-row hit targets track the planned-args rows in both toggle states (hit-testing and render share the row-budget fn).
    #[test]
    fn permission_item_at_tracks_args_rows_collapsed_and_expanded() {
        let mut agent = make_agent();
        setup_permission(&mut agent);
        agent.pane_areas.prompt = Rect::new(0, 20, 80, 20);
        agent.permission_queue.front_mut().unwrap().description =
            (0..10).map(|i| format!("\"k{i}\": {i},")).collect();
        repaint(&mut agent);
        assert_eq!(agent.permission_item_at(10, 27), None, "chrome row");
        assert_eq!(agent.permission_item_at(10, 28), Some(0));
        assert_eq!(agent.permission_item_at(10, 30), Some(2));
        agent.permission_queue.front_mut().unwrap().args_expanded = true;
        assert_eq!(
            agent.permission_item_at(10, 28),
            Some(0),
            "not repainted yet"
        );
        repaint(&mut agent);
        assert_eq!(agent.permission_item_at(10, 28), None, "now a chrome row");
        assert_eq!(agent.permission_item_at(10, 33), Some(0));
        assert_eq!(agent.permission_item_at(10, 35), Some(2));
    }
    fn repaint(agent: &mut AgentView) {
        let area = agent.pane_areas.prompt;
        crate::views::permission_view::render_permission_view(
            &mut ratatui::buffer::Buffer::empty(area),
            area,
            agent.permission_queue.front_mut().unwrap(),
            "",
            None,
            None,
            &crate::theme::Theme::current(),
            true,
        );
    }
    /// Ctrl+F opens the argument lines and a double click lands on the row the user saw, not the one now under it.
    #[test]
    fn a_double_click_after_ctrl_f_acts_on_the_row_that_was_painted() {
        let mut agent = make_agent();
        setup_permission(&mut agent);
        agent.pane_areas.prompt = Rect::new(0, 20, 80, 20);
        agent.permission_queue.front_mut().unwrap().description =
            (0..6).map(|i| format!("\"k{i}\": {i},")).collect();
        repaint(&mut agent);
        let reject_y = (20..40)
            .find(|y| agent.permission_item_at(10, *y) == Some(2))
            .expect("reject row");
        let registry = ActionRegistry::defaults();
        agent.handle_input(
            &Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            &registry,
        );
        let mut click = |agent: &mut AgentView| {
            agent.handle_input(
                &Event::Mouse(MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 10,
                    row: reject_y,
                    modifiers: KeyModifiers::NONE,
                }),
                &registry,
            )
        };
        click(&mut agent);
        match click(&mut agent) {
            InputOutcome::Action(Action::PermissionSelect(id)) => {
                assert_eq!(id.0.as_ref(), "opt-reject-once");
            }
            other => panic!("{other:?}"),
        }
        repaint(&mut agent);
        assert_ne!(
            agent.permission_item_at(10, reject_y),
            Some(2),
            "the rows did move"
        );
    }
    /// Two clicks read on a row before Ctrl+F's redraw moved the rows, handled after it, answer nothing
    /// (the row under them is now Allow-always); the same two read later do. Failed before: the card's own timestamp had not
    /// changed, so the clicks were admitted onto the new geometry.
    #[test]
    fn two_clicks_read_before_a_redraw_moved_the_rows_answer_nothing() {
        use std::time::{Duration, Instant};
        let mut agent = make_agent();
        setup_permission(&mut agent);
        agent.pane_areas.prompt = Rect::new(0, 20, 80, 20);
        agent.permission_queue.front_mut().unwrap().description =
            (0..6).map(|i| format!("\"k{i}\": {i},")).collect();
        repaint(&mut agent);
        agent.note_card_geometry();
        let registry = ActionRegistry::defaults();
        let read = Instant::now();
        agent.handle_input(
            &Event::Key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)),
            &registry,
        );
        repaint(&mut agent);
        agent.note_card_geometry();
        let y = (20..40)
            .find(|y| agent.permission_item_at(10, *y) == Some(1))
            .expect("allow-always row");
        let click = |agent: &mut AgentView, at: Instant| {
            agent.input_arrived = Some(at);
            let outcome = click_at(agent, &registry, y);
            agent.input_arrived = None;
            outcome
        };
        click(&mut agent, read);
        assert!(!matches!(
            click(&mut agent, read),
            InputOutcome::Action(Action::PermissionSelect(_))
        ));
        let later = Instant::now() + Duration::from_secs(5);
        click(&mut agent, later);
        assert!(matches!(
            click(&mut agent, later + Duration::from_millis(50)),
            InputOutcome::Action(Action::PermissionSelect(_))
        ));
    }
    fn click_at(agent: &mut AgentView, registry: &ActionRegistry, row: u16) -> InputOutcome {
        agent.handle_input(
            &Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row,
                modifiers: crossterm::event::KeyModifiers::empty(),
            }),
            registry,
        )
    }
    fn click_row(agent: &mut AgentView, registry: &ActionRegistry, idx: u16) -> InputOutcome {
        click_at(agent, registry, OPTIONS_START_Y + idx)
    }
    #[test]
    fn double_click_on_permission_row_submits_that_row() {
        let mut agent = make_agent();
        setup_permission(&mut agent);
        let registry = ActionRegistry::defaults();
        let first = click_row(&mut agent, &registry, 1);
        assert!(matches!(first, InputOutcome::Changed));
        assert_eq!(agent.permission_queue.front().unwrap().active_idx, 1);
        let second = click_row(&mut agent, &registry, 1);
        match second {
            InputOutcome::Action(Action::PermissionSelect(id)) => {
                assert_eq!(id.0.as_ref(), "opt-allow-always");
            }
            other => panic!("expected PermissionSelect, got {other:?}"),
        }
        assert!(agent.last_permission_click.is_none());
    }
    #[test]
    fn clicks_on_two_different_rows_select_but_do_not_submit() {
        let mut agent = make_agent();
        setup_permission(&mut agent);
        let registry = ActionRegistry::defaults();
        let first = click_row(&mut agent, &registry, 0);
        assert!(matches!(first, InputOutcome::Changed));
        assert_eq!(agent.permission_queue.front().unwrap().active_idx, 0);
        let second = click_row(&mut agent, &registry, 1);
        assert!(
            matches!(second, InputOutcome::Changed),
            "click on a different row must select, not submit; got {second:?}"
        );
        assert_eq!(agent.permission_queue.front().unwrap().active_idx, 1);
        assert!(matches!(agent.last_permission_click, Some((_, 1))));
    }
    #[test]
    fn slow_second_click_on_same_row_does_not_submit() {
        let mut agent = make_agent();
        setup_permission(&mut agent);
        let registry = ActionRegistry::defaults();
        let first = click_row(&mut agent, &registry, 1);
        assert!(matches!(first, InputOutcome::Changed));
        let stale = Instant::now() - Duration::from_millis(MULTI_CLICK_TIMEOUT_MS as u64 + 50);
        agent.last_permission_click = Some((stale, 1));
        let second = click_row(&mut agent, &registry, 1);
        assert!(
            matches!(second, InputOutcome::Changed),
            "second click after the double-click window must not submit; got {second:?}"
        );
        assert_eq!(agent.permission_queue.front().unwrap().active_idx, 1);
        assert!(matches!(agent.last_permission_click, Some((_, 1))));
    }
    #[test]
    fn click_on_chrome_between_row_clicks_does_not_submit() {
        let mut agent = make_agent();
        setup_permission(&mut agent);
        let registry = ActionRegistry::defaults();
        let first = click_row(&mut agent, &registry, 1);
        assert!(matches!(first, InputOutcome::Changed));
        let chrome = click_at(&mut agent, &registry, OPTIONS_START_Y - 1);
        assert!(matches!(chrome, InputOutcome::Changed));
        assert!(agent.last_permission_click.is_none());
        let third = click_row(&mut agent, &registry, 1);
        assert!(
            matches!(third, InputOutcome::Changed),
            "row click after an intervening chrome click must not submit; got {third:?}"
        );
        assert!(matches!(agent.last_permission_click, Some((_, 1))));
    }
}
#[cfg(test)]
mod permission_scope_key_tests {
    use super::test_fixtures::make_agent;
    use super::*;
    use agent_client_protocol as acp;
    use std::sync::Arc;
    fn option(id: &str, kind: acp::PermissionOptionKind) -> acp::PermissionOption {
        acp::PermissionOption::new(
            acp::PermissionOptionId::new(Arc::from(id)),
            id.to_string(),
            kind,
        )
    }
    /// Bash permission with both scoped rows and a 3-word primary command, mirroring the prompter's `[allow-always, once, reject, reject-always]`.
    fn setup_bash_permission(agent: &mut AgentView) {
        let mut perm = super::test_fixtures::make_followup_permission_state();
        perm.focus = crate::views::permission_view::PermissionFocus::Options;
        perm.options = vec![
            option(
                "allow-always-command",
                acp::PermissionOptionKind::AllowAlways,
            ),
            option("allow-once", acp::PermissionOptionKind::AllowOnce),
            option("reject-once", acp::PermissionOptionKind::RejectOnce),
            option(
                "reject-always-command",
                acp::PermissionOptionKind::RejectAlways,
            ),
        ];
        perm.bash_highlights = Some(
            fuigo_workspace::permission::bash_command_splitting::BashCommandHighlights {
                prefix: vec![],
                highlighted_words: vec!["cargo".into(), "test".into(), "--workspace".into()],
                suffix: vec![],
            },
        );
        perm.bash_selection_count = 2;
        perm.bash_deny_selection_count = 2;
        agent.permission_queue.push_back(perm);
    }
    /// ←/→ on the "Never allow" (RejectAlways) row must adjust the scope in place.
    /// Never yank the cursor onto the AllowAlways row, where Enter would persist a whitelist for the words the user was narrowing a deny for.
    #[test]
    fn scope_keys_keep_cursor_on_reject_always_row() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        agent.permission_queue.front_mut().unwrap().active_idx = 3;
        let left = KeyEvent::new(KeyCode::Left, KeyModifiers::empty());
        let outcome = agent.handle_permission_key(&left);
        assert!(matches!(outcome, InputOutcome::Changed));
        let perm = agent.permission_queue.front().unwrap();
        assert_eq!(perm.active_idx, 3, "cursor must stay on the deny row");
        assert_eq!(
            perm.bash_deny_selection_count, 1,
            "← on the deny row narrows the deny scope"
        );
        assert_eq!(
            perm.bash_selection_count, 2,
            "the allow scope is untouched from the deny row"
        );
    }
    /// Dangerous commands pin the scope to the full command: ← must not narrow below it.
    /// Enforcement ignores dangerous prefix grants, so a narrowed selection would save a rule that never matches.
    #[test]
    fn scope_left_is_clamped_for_dangerous_commands() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        {
            let perm = agent.permission_queue.front_mut().unwrap();
            perm.bash_highlights = Some(
                fuigo_workspace::permission::bash_command_splitting::BashCommandHighlights {
                    prefix: vec![],
                    highlighted_words: vec!["git".into(), "push".into(), "origin".into()],
                    suffix: vec![],
                },
            );
            perm.bash_selection_count = 3;
            perm.active_idx = 0;
        }
        let left = KeyEvent::new(KeyCode::Left, KeyModifiers::empty());
        agent.handle_permission_key(&left);
        {
            let perm = agent.permission_queue.front().unwrap();
            assert_eq!(
                perm.bash_selection_count, 3,
                "← must not narrow a dangerous allow below the full scope"
            );
        }
        {
            let perm = agent.permission_queue.front_mut().unwrap();
            perm.bash_deny_selection_count = 3;
            perm.active_idx = 3;
        }
        agent.handle_permission_key(&left);
        let perm = agent.permission_queue.front().unwrap();
        assert_eq!(
            perm.bash_deny_selection_count, 2,
            "← on the deny row narrows even for dangerous commands"
        );
        assert!(
            perm.has_adjustable_scope(),
            "arrows stay advertised while the deny row is adjustable"
        );
    }
    /// The allow arrow skips an argv-ambiguous intermediate scope (a quoted arg with a space) that would persist nothing.
    /// It lands on the next scope that saves a working grant.
    #[test]
    fn allow_scope_skips_ambiguous_intermediate() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        {
            let perm = agent.permission_queue.front_mut().unwrap();
            perm.bash_highlights = Some(
                fuigo_workspace::permission::bash_command_splitting::BashCommandHighlights {
                    prefix: vec![],
                    highlighted_words: vec![
                        "git".into(),
                        "show".into(),
                        "-e".into(),
                        "A B".into(),
                        "file".into(),
                    ],
                    suffix: vec![],
                },
            );
            perm.bash_selection_count = 3;
            perm.active_idx = 0;
        }
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::empty());
        agent.handle_permission_key(&right);
        assert_eq!(
            agent.permission_queue.front().unwrap().bash_selection_count,
            5,
            "→ must skip the argv-ambiguous scope 4"
        );
        let left = KeyEvent::new(KeyCode::Left, KeyModifiers::empty());
        agent.handle_permission_key(&left);
        assert_eq!(
            agent.permission_queue.front().unwrap().bash_selection_count,
            3,
            "← must skip the argv-ambiguous scope 4"
        );
    }
    /// From a non-scoped row ←/→ still jump the cursor to the AllowAlways row, so the scope feature is discoverable.
    #[test]
    fn scope_keys_still_jump_from_neutral_row() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        agent.permission_queue.front_mut().unwrap().active_idx = 1;
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::empty());
        let outcome = agent.handle_permission_key(&right);
        assert!(matches!(outcome, InputOutcome::Changed));
        let perm = agent.permission_queue.front().unwrap();
        assert_eq!(perm.active_idx, 0, "cursor jumps to the AllowAlways row");
        assert_eq!(perm.bash_selection_count, 3, "→ must still expand scope");
    }
    /// Stale bash selection meta without the scoped rows (multi-command script, gate off, or an old client) must leave ←/→ inert.
    /// No cursor jump and no selection change.
    #[test]
    fn scope_keys_are_inert_without_scoped_rows() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        {
            let perm = agent.permission_queue.front_mut().unwrap();
            perm.options = vec![
                option("allow-once", acp::PermissionOptionKind::AllowOnce),
                option("reject-once", acp::PermissionOptionKind::RejectOnce),
            ];
            perm.active_idx = 0;
        }
        for code in [KeyCode::Left, KeyCode::Right] {
            let key = KeyEvent::new(code, KeyModifiers::empty());
            let _ = agent.handle_permission_key(&key);
            let perm = agent.permission_queue.front().unwrap();
            assert_eq!(
                perm.bash_selection_count, 2,
                "selection scope must not change without scoped rows"
            );
            assert_eq!(perm.active_idx, 0, "cursor must not jump");
        }
    }
    /// A decoy `AllowAlways`-kind option sits before the exact bash allow row.
    /// It must not capture the arrow jump, the `e` editor entry, or the editor's Enter submit; all three must target `allow-always-command`.
    #[test]
    fn scoped_actions_target_exact_allow_always_command_id() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        {
            let perm = agent.permission_queue.front_mut().unwrap();
            let mut options = vec![option(
                "always-allow",
                acp::PermissionOptionKind::AllowAlways,
            )];
            options.append(&mut perm.options);
            perm.options = options;
            perm.active_idx = 2;
        }
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::empty());
        let _ = agent.handle_permission_key(&right);
        assert_eq!(
            agent.permission_queue.front().unwrap().active_idx,
            1,
            "arrows must jump to allow-always-command, not the decoy"
        );
        agent.permission_queue.front_mut().unwrap().active_idx = 2;
        let e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::empty());
        let _ = agent.handle_permission_key(&e);
        {
            let perm = agent.permission_queue.front().unwrap();
            assert_eq!(
                perm.focus,
                crate::views::permission_view::PermissionFocus::PatternEdit
            );
            assert_eq!(perm.active_idx, 1, "`e` must land on allow-always-command");
        }
        agent.composer_key_at = None; // a pause after `e`
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::empty());
        let outcome = agent.handle_permission_key(&enter);
        match outcome {
            InputOutcome::Action(Action::PermissionSelect(id)) => {
                assert_eq!(id.0.as_ref(), "allow-always-command");
            }
            other => {
                panic!("expected PermissionSelect(allow-always-command), got {other:?}")
            }
        }
    }
    /// A catch-all pattern must not submit from the editor.
    /// The manager would silently refuse to persist it, and the user would be re-prompted after believing a rule was saved.
    #[test]
    fn pattern_editor_refuses_catchall_submit() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        let e = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::empty());
        let _ = agent.handle_permission_key(&e);
        agent.pattern_opened_at = None; // a pause after `e`
        let ctrl_u = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL);
        let _ = agent.handle_permission_key(&ctrl_u);
        let star = KeyEvent::new(KeyCode::Char('*'), KeyModifiers::empty());
        let _ = agent.handle_permission_key(&star);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::empty());
        let outcome = agent.handle_permission_key(&enter);
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "catch-all pattern must not submit, got {outcome:?}"
        );
        assert_eq!(
            agent.permission_queue.front().unwrap().focus,
            crate::views::permission_view::PermissionFocus::PatternEdit,
            "editor stays open for the user to narrow the pattern"
        );
    }
    /// Only the exact `reject-always-command` row is present; the allow row may be suppressed as unhonorable.
    /// ←/→ adjust the deny scope in place on that row.
    /// From a neutral row they land on the deny row, never on an invisible allow count.
    #[test]
    fn reject_only_scoped_row_adjusts_in_place_without_allow_jump() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        {
            let perm = agent.permission_queue.front_mut().unwrap();
            perm.options = vec![
                option("allow-once", acp::PermissionOptionKind::AllowOnce),
                option(
                    "reject-always-command",
                    acp::PermissionOptionKind::RejectAlways,
                ),
            ];
            perm.active_idx = 1;
        }
        let left = KeyEvent::new(KeyCode::Left, KeyModifiers::empty());
        let _ = agent.handle_permission_key(&left);
        {
            let perm = agent.permission_queue.front().unwrap();
            assert_eq!(perm.active_idx, 1, "cursor stays on the deny row");
            assert_eq!(
                perm.bash_deny_selection_count, 1,
                "← must still narrow the deny scope"
            );
        }
        agent.permission_queue.front_mut().unwrap().active_idx = 0;
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::empty());
        let _ = agent.handle_permission_key(&right);
        let perm = agent.permission_queue.front().unwrap();
        assert_eq!(perm.active_idx, 1, "arrows land on the deny row");
        assert_eq!(
            perm.bash_deny_selection_count, 2,
            "→ expands the deny scope"
        );
        assert_eq!(
            perm.bash_selection_count, 2,
            "the invisible allow count is untouched"
        );
    }
    /// Ctrl-F toggles args expansion in both focus modes when the prompt shows planned MCP args.
    /// It works even when remember_tool_approvals=false strips the always-allow row and leaves `mcp_scope` unset.
    #[test]
    fn ctrl_f_toggles_args_expansion_when_args_present() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        let ctrl_f = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
        agent.handle_permission_key(&ctrl_f);
        assert!(
            !agent.permission_queue.front().unwrap().args_expanded,
            "Ctrl-F must be a no-op without args"
        );
        {
            let perm = agent.permission_queue.front_mut().unwrap();
            perm.bash_highlights = None;
            perm.description = vec!["{".into(), "  \"k\": 1".into(), "}".into()];
        }
        let outcome = agent.handle_permission_key(&ctrl_f);
        assert!(matches!(outcome, InputOutcome::Changed));
        assert!(agent.permission_queue.front().unwrap().args_expanded);
        agent.permission_queue.front_mut().unwrap().focus =
            crate::views::permission_view::PermissionFocus::FollowupInput;
        let outcome = agent.handle_permission_key(&ctrl_f);
        assert!(matches!(outcome, InputOutcome::Changed));
        assert!(!agent.permission_queue.front().unwrap().args_expanded);
    }
    /// Protected-edit prompts reuse `description` for warning prose and carry the session-edits row.
    /// With no MCP args and no long bash there is nothing collapsible, so Ctrl-F must stay a no-op.
    #[test]
    fn ctrl_f_is_noop_for_protected_edit_description() {
        let mut agent = make_agent();
        let mut perm = super::test_fixtures::make_followup_permission_state();
        perm.focus = crate::views::permission_view::PermissionFocus::Options;
        perm.description = vec![
            "Warning: this file is protected".into(),
            "Edits outside the workspace need approval".into(),
        ];
        perm.options = vec![
            option("allow-once", acp::PermissionOptionKind::AllowOnce),
            option(
                fuigo_workspace::permission::ALLOW_EDITS_SESSION_OPTION_ID,
                acp::PermissionOptionKind::AllowAlways,
            ),
            option("reject-once", acp::PermissionOptionKind::RejectOnce),
        ];
        agent.permission_queue.push_back(perm);
        agent.pane_areas.prompt = ratatui::layout::Rect::new(0, 20, 80, 10);
        let ctrl_f = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
        agent.handle_permission_key(&ctrl_f);
        assert!(
            !agent.permission_queue.front().unwrap().args_expanded,
            "protected-edit description must not toggle"
        );
    }
    /// Ctrl-F toggles a bash script that wraps past the collapsed budget; short scripts keep it a no-op (nothing collapsible).
    #[test]
    fn ctrl_f_toggles_bash_expansion_when_script_is_long() {
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        agent.pane_areas.prompt = ratatui::layout::Rect::new(0, 20, 80, 10);
        let ctrl_f = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
        agent.permission_queue.front_mut().unwrap().bash_command_raw = Some("echo short".into());
        agent.handle_permission_key(&ctrl_f);
        assert!(
            !agent.permission_queue.front().unwrap().args_expanded,
            "Ctrl-F must be a no-op on a short script"
        );
        agent.permission_queue.front_mut().unwrap().bash_command_raw = Some(
            (0..12)
                .map(|i| format!("echo line{i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let outcome = agent.handle_permission_key(&ctrl_f);
        assert!(matches!(outcome, InputOutcome::Changed));
        assert!(agent.permission_queue.front().unwrap().args_expanded);
        let outcome = agent.handle_permission_key(&ctrl_f);
        assert!(matches!(outcome, InputOutcome::Changed));
        assert!(!agent.permission_queue.front().unwrap().args_expanded);
    }
    /// Ctrl-F is handled before the focus match, so it toggles in Options, FollowupInput, and PatternEdit alike.
    /// The footer hint shows in all three for the same reason.
    #[test]
    fn ctrl_f_toggles_in_every_focus_mode() {
        use crate::views::permission_view::PermissionFocus;
        let mut agent = make_agent();
        setup_bash_permission(&mut agent);
        agent.pane_areas.prompt = ratatui::layout::Rect::new(0, 20, 80, 10);
        agent.permission_queue.front_mut().unwrap().bash_command_raw = Some(
            (0..12)
                .map(|i| format!("echo line{i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let ctrl_f = KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL);
        for focus in [
            PermissionFocus::Options,
            PermissionFocus::FollowupInput,
            PermissionFocus::PatternEdit,
        ] {
            {
                let perm = agent.permission_queue.front_mut().unwrap();
                perm.focus = focus;
                perm.args_expanded = false;
            }
            let outcome = agent.handle_permission_key(&ctrl_f);
            assert!(matches!(outcome, InputOutcome::Changed), "{focus:?}");
            assert!(
                agent.permission_queue.front().unwrap().args_expanded,
                "Ctrl-F must expand in {focus:?}"
            );
        }
    }
}
#[cfg(test)]
mod question_no_freeform_tests {
    //! Freeform ("Other") gating for `no_freeform` question modals, e.g. the usage-limit notice.
    //! Regression tests for the bug where clicking under the last option of the upsell selected the (hidden) freeform row.
    //! That let the user type into a modal that offers no free text.
    use super::super::test_fixtures::make_agent;
    use crate::actions::ActionRegistry;
    use crate::app::agent_view::AgentView;
    use crate::views::prompt_widget::StashedPrompt;
    use crate::views::question_view::{QuestionFocus, QuestionSelection, QuestionViewState};
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    /// Fixed options, single-select; shaped like the free-usage upsell.
    fn upsell_question() -> Question {
        let opt = |label: &str, desc: &str| QuestionOption {
            label: label.into(),
            description: desc.into(),
            preview: None,
            id: None,
        };
        Question {
            question: "You hit your free usage limit.".into(),
            options: vec![
                opt("Open billing", "Manage credits"),
                opt("Try again", "Resubmit the prompt"),
            ],
            multi_select: Some(false),
            id: None,
        }
    }
    pub(super) fn open_question(agent: &mut AgentView, no_freeform: bool) {
        let state = QuestionViewState::new(
            "tc-upsell".into(),
            vec![upsell_question()],
            StashedPrompt::default(),
        );
        agent.question_view = Some(if no_freeform {
            state.with_no_freeform()
        } else {
            state
        });
    }
    /// Draw one 80x30 frame so `pane_areas` and `question_scroll_region` hold the real rendered layout the mouse handler hit-tests against.
    pub(super) fn draw_frame(agent: &mut AgentView) {
        let area = Rect::new(0, 0, 80, 30);
        let reg = ActionRegistry::defaults();
        let bundle = crate::app::bundle::BundleState::default();
        let mut buf = Buffer::empty(area);
        let mut scratch = crate::scrollback::render::ScratchBuffer::new();
        agent.last_terminal_size = (80, 30);
        agent.draw(
            area,
            &mut buf,
            &reg,
            &mut scratch,
            None,
            false,
            crate::app::agent_view::BannerSlotParams::none(),
            &bundle,
            false,
            false,
            &mut Vec::new(),
            crate::app::agent_view::AppRenderParams::default(),
        );
    }
    pub(super) fn down(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }
    fn moved(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: col,
            row,
            modifiers: KeyModifiers::empty(),
        }
    }
    pub(super) fn qv(agent: &AgentView) -> &QuestionViewState {
        agent.question_view.as_ref().expect("question view open")
    }
    /// Clicking the empty rows under the last option (option gap, footer) must be inert on a `no_freeform` modal.
    /// No InputMode, no freeform selection, no cursor move.
    #[test]
    fn click_below_last_option_is_inert_when_no_freeform() {
        let mut agent = make_agent();
        open_question(&mut agent, true);
        draw_frame(&mut agent);
        let (_, scroll_bottom) = agent.question_scroll_region.expect("scroll region set");
        let col = agent.pane_areas.prompt.x + 5;
        let pane_bottom = agent.pane_areas.prompt.y + agent.pane_areas.prompt.height;
        for row in scroll_bottom..pane_bottom {
            let _ = agent.handle_question_mouse(&down(col, row));
            let state = qv(&agent);
            assert_eq!(
                state.focus,
                QuestionFocus::Navigation,
                "row {row}: click below options must not enter InputMode"
            );
            assert!(
                !state.per_question_freeform_selected[0],
                "row {row}: freeform must not get selected"
            );
            assert!(
                matches!(state.selections[0], QuestionSelection::Single(None)),
                "row {row}: no option may get selected"
            );
            assert_eq!(state.cursor(), 0, "row {row}: cursor must not move");
        }
    }
    /// The last option row of a `no_freeform` modal occupies the screen row that hosts the sticky freeform row on regular modals.
    /// Clicking it must toggle that option, not freeform.
    #[test]
    fn click_last_option_row_toggles_option_when_no_freeform() {
        let mut agent = make_agent();
        open_question(&mut agent, true);
        draw_frame(&mut agent);
        let (_, scroll_bottom) = agent.question_scroll_region.expect("scroll region set");
        let col = agent.pane_areas.prompt.x + 5;
        let last_option_row = scroll_bottom - 1;
        let _ = agent.handle_question_mouse(&down(col, last_option_row));
        let state = qv(&agent);
        assert_eq!(state.focus, QuestionFocus::Navigation);
        assert_eq!(state.cursor(), 1, "cursor lands on the last option");
        assert!(
            matches!(state.selections[0], QuestionSelection::Single(Some(1))),
            "click selects the last option, got {:?}",
            state.selections[0]
        );
        assert!(!state.per_question_freeform_selected[0]);
    }
    /// Hovering the rows below the options must not highlight the (nonexistent) freeform row on a `no_freeform` modal.
    #[test]
    fn hover_below_last_option_is_inert_when_no_freeform() {
        let mut agent = make_agent();
        open_question(&mut agent, true);
        draw_frame(&mut agent);
        let (_, scroll_bottom) = agent.question_scroll_region.expect("scroll region set");
        let col = agent.pane_areas.prompt.x + 5;
        let _ = agent.handle_question_mouse(&moved(col, scroll_bottom));
        assert_eq!(
            agent.hovered_question_item, None,
            "no phantom freeform hover below the options"
        );
    }
    /// The `z` shortcut (jump to freeform) must be inert on a `no_freeform` modal.
    #[test]
    fn z_key_is_inert_when_no_freeform() {
        let mut agent = make_agent();
        open_question(&mut agent, true);
        draw_frame(&mut agent);
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        let _ = agent.handle_question_key(&z);
        let state = qv(&agent);
        assert_eq!(state.focus, QuestionFocus::Navigation);
        assert_eq!(state.cursor(), 0, "z must not move the cursor");
        assert!(!state.per_question_freeform_selected[0]);
    }
    /// Control group: on a regular modal (freeform present) the sticky freeform row sits one row below the options.
    /// Clicking it still selects freeform and enters InputMode, and `z` still works.
    #[test]
    fn freeform_modal_click_and_z_still_enter_input_mode() {
        let mut agent = make_agent();
        open_question(&mut agent, false);
        draw_frame(&mut agent);
        let (_, scroll_bottom) = agent.question_scroll_region.expect("scroll region set");
        let col = agent.pane_areas.prompt.x + 5;
        let _ = agent.handle_question_mouse(&down(col, scroll_bottom));
        {
            let state = qv(&agent);
            assert_eq!(
                state.focus,
                QuestionFocus::InputMode,
                "clicking the sticky freeform row enters InputMode"
            );
            assert!(state.per_question_freeform_selected[0]);
        }
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let _ = agent.handle_question_key(&esc);
        assert_eq!(qv(&agent).focus, QuestionFocus::Navigation);
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        let _ = agent.handle_question_key(&z);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
    }
}
#[cfg(test)]
mod question_freeform_chip_tests {
    //! Paste-chip round trip through the question freeform input.
    //! Re-entering input mode used to reload the unchanged draft with a wholesale `set_text`, expanding every chip into raw text.
    use super::super::test_fixtures::make_agent;
    use super::question_no_freeform_tests::{down, draw_frame, open_question, qv};
    use crate::app::agent_view::AgentView;
    use crate::views::prompt_widget::KIND_PASTE;
    use crate::views::question_view::QuestionFocus;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    const PASTE: &str = "line 1\nline 2\nline 3\nline 4\nline 5";
    fn paste_chip_count(agent: &AgentView) -> usize {
        agent
            .prompt
            .textarea()
            .elements()
            .iter()
            .filter(|e| e.kind == KIND_PASTE)
            .count()
    }
    /// Multi-line paste folds into a chip; Esc out and Enter back in must keep the chip folded (not raw expanded text).
    /// The string slot keeps the full paste for the submit payload.
    #[test]
    fn paste_chip_survives_input_mode_round_trip() {
        let mut agent = make_agent();
        open_question(&mut agent, false);
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        let _ = agent.handle_question_key(&z);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
        let _ = agent.prompt.handle_paste(PASTE);
        assert_eq!(paste_chip_count(&agent), 1, "paste must fold into a chip");
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let _ = agent.handle_question_key(&esc);
        assert_eq!(qv(&agent).focus, QuestionFocus::Navigation);
        assert_eq!(qv(&agent).per_question_freeform[0], PASTE);
        assert!(qv(&agent).per_question_freeform_selected[0]);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let _ = agent.handle_question_key(&enter);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
        assert_eq!(
            paste_chip_count(&agent),
            1,
            "re-entering input mode must keep the folded chip"
        );
        assert_eq!(agent.prompt.text(), PASTE, "buffer text must round-trip");
    }
    /// A slot rewritten elsewhere (e.g. by the dashboard peek answer path) no longer matches the live draft.
    /// Re-entry must then take the normal `set_text` path and show the rewritten slot.
    #[test]
    fn rewritten_slot_replaces_stale_draft() {
        let mut agent = make_agent();
        open_question(&mut agent, false);
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        let _ = agent.handle_question_key(&z);
        let _ = agent.prompt.handle_paste(PASTE);
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let _ = agent.handle_question_key(&esc);
        agent.question_view.as_mut().unwrap().per_question_freeform[0] = "peek answer".to_string();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let _ = agent.handle_question_key(&enter);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
        assert_eq!(
            agent.prompt.text(),
            "peek answer",
            "a stale draft must not shadow the rewritten slot"
        );
        assert_eq!(paste_chip_count(&agent), 0);
    }
    /// Double-click on the chip inside the question freeform input expands it, exactly like the main prompt; a single click must not.
    #[test]
    fn double_click_expands_chip_in_question_input() {
        let mut agent = make_agent();
        open_question(&mut agent, false);
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        let _ = agent.handle_question_key(&z);
        let _ = agent.prompt.handle_paste(PASTE);
        assert_eq!(paste_chip_count(&agent), 1);
        draw_frame(&mut agent);
        let ta = agent.prompt.textarea_area();
        assert!(ta.area() > 0, "inline textarea must have rendered");
        let (col, row) = (ta.x + 2, ta.y);
        let _ = agent.handle_question_mouse(&down(col, row));
        assert_eq!(
            paste_chip_count(&agent),
            1,
            "a single click must not expand the chip"
        );
        let _ = agent.handle_question_mouse(&down(col, row));
        assert_eq!(
            paste_chip_count(&agent),
            0,
            "double-click must expand the chip"
        );
        assert_eq!(agent.prompt.text(), PASTE, "content inlined as plain text");
        assert_eq!(
            qv(&agent).focus,
            QuestionFocus::InputMode,
            "expanding must not leave input mode"
        );
    }
    /// A textarea click from before leaving InputMode must not pair with the first click after re-entry as a double-click.
    /// Exits clear the pairing timer.
    #[test]
    fn click_before_exit_does_not_pair_with_click_after_reentry() {
        let mut agent = make_agent();
        open_question(&mut agent, false);
        let z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        let _ = agent.handle_question_key(&z);
        let _ = agent.prompt.handle_paste(PASTE);
        draw_frame(&mut agent);
        let ta = agent.prompt.textarea_area();
        let (col, row) = (ta.x + 2, ta.y);
        let _ = agent.handle_question_mouse(&down(col, row));
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        let _ = agent.handle_question_key(&esc);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let _ = agent.handle_question_key(&enter);
        let _ = agent.handle_question_mouse(&down(col, row));
        assert_eq!(paste_chip_count(&agent), 1, "chip must stay folded");
    }
}
#[cfg(test)]
mod question_answer_focus_tests {
    //! The question card's answer walk.
    //! Tab used to hand focus to the scrollback while the card stayed drawn; these tests pin the walk that replaced it.
    use super::super::test_fixtures::make_agent;
    use super::super::{AgentPane, AgentView};
    use super::question_no_freeform_tests::open_question;
    use crate::actions::ActionRegistry;
    use crate::app::app_view::InputOutcome;
    use crate::views::prompt_widget::StashedPrompt;
    use crate::views::question_view::{QuestionFocus, QuestionSelection, QuestionViewState};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
    fn question(prompt: &str, labels: &[&str]) -> Question {
        Question {
            question: prompt.into(),
            options: labels
                .iter()
                .map(|label| QuestionOption {
                    label: (*label).into(),
                    description: "why".into(),
                    preview: None,
                    id: None,
                })
                .collect(),
            multi_select: Some(false),
            id: None,
        }
    }
    fn open_two_questions(agent: &mut AgentView) {
        agent.question_view = Some(QuestionViewState::new(
            "tc-tab".into(),
            vec![
                question("First?", &["Alpha", "Beta"]),
                question("Second?", &["Gamma", "Delta"]),
            ],
            StashedPrompt::default(),
        ));
    }
    fn press(agent: &mut AgentView, code: KeyCode, modifiers: KeyModifiers) {
        let _ = agent.handle_question_key_for_test(&KeyEvent::new(code, modifiers));
    }
    fn tab(agent: &mut AgentView) {
        press(agent, KeyCode::Tab, KeyModifiers::NONE);
    }
    fn qv(agent: &AgentView) -> &QuestionViewState {
        agent.question_view.as_ref().expect("question view open")
    }
    /// (question index, cursor row).
    fn stop(agent: &AgentView) -> (usize, usize) {
        (qv(agent).active_tab, qv(agent).cursor())
    }
    fn hint_labels(agent: &AgentView) -> Vec<String> {
        agent
            .current_shortcut_hints(&ActionRegistry::defaults(), false)
            .iter()
            .map(|hint| hint.label.to_string())
            .collect()
    }
    #[test]
    fn r2_3_up_in_file_dropdown_keeps_answer_input() {
        let mut agent = make_agent();
        agent.pane_areas.prompt = ratatui::layout::Rect::new(0, 0, 80, 5);
        open_two_questions(&mut agent);
        let question = agent.question_view.as_mut().unwrap();
        question.set_cursor(2);
        question.activate_freeform_input();
        agent.prompt.set_text_preserving("@s");
        agent.prompt.textarea.set_cursor(2);
        let context = crate::views::file_search::context::detect("@s", 2).unwrap();
        let results = ["src", "scripts"]
            .into_iter()
            .map(|path| fuigo_workspace::file_system::FuzzyMatchResult {
                path: nucleo::Utf32String::from(path),
                score: 100,
                indices: vec![],
                is_dir: true,
            })
            .collect();
        agent.prompt.file_search.set_test_state(context, results, 1);
        assert!(agent.prompt.any_dropdown_open());
        press(&mut agent, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
        assert!(agent.prompt.file_search_visible());
        assert_eq!(agent.prompt.file_search.selected(), 0);
    }

    #[test]
    fn r2_3_up_with_completion_dropdown_keeps_input() {
        let mut agent = make_agent();
        open_two_questions(&mut agent);
        agent.question_view.as_mut().unwrap().set_cursor(2);
        agent
            .question_view
            .as_mut()
            .unwrap()
            .activate_freeform_input();
        agent.prompt.set_text_preserving("draft");
        agent.prompt.suggestions.dropdown.open = true;
        assert!(agent.prompt.any_dropdown_open());
        press(&mut agent, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
    }

    #[test]
    fn r2_3_up_in_free_text_only_question_keeps_input() {
        let mut agent = make_agent();
        agent.question_view = Some(QuestionViewState::new(
            "free".into(),
            vec![question("Why?", &[])],
            StashedPrompt::default(),
        ));
        agent
            .question_view
            .as_mut()
            .unwrap()
            .activate_freeform_input();
        agent.prompt.set_text_preserving("answer");
        press(&mut agent, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
    }

    #[test]
    fn row_82_b10_up_from_first_answer_line_returns_to_option() {
        let mut agent = crate::app::agent_view::test_fixtures::make_agent();
        open_two_questions(&mut agent);
        let question = agent.question_view.as_mut().unwrap();
        question.set_cursor(2);
        question.activate_freeform_input();
        agent.prompt.set_text_preserving("draft answer");
        press(&mut agent, KeyCode::Home, KeyModifiers::NONE);
        press(&mut agent, KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(qv(&agent).focus, QuestionFocus::Navigation);
        assert_eq!(qv(&agent).cursor(), 1);
        assert_eq!(qv(&agent).per_question_freeform[0], "draft answer");
    }

    #[test]
    fn tab_stays_inside_the_current_question() {
        let mut agent = make_agent();
        open_two_questions(&mut agent);
        let mut visited = vec![stop(&agent)];
        for _ in 0..6 {
            tab(&mut agent);
            visited.push(stop(&agent));
        }
        assert_eq!(
            visited,
            vec![(0, 0), (0, 1), (0, 2), (0, 0), (0, 1), (0, 2), (0, 0)],
            "Tab loops over question 1's answers; question 2 is only reachable with h/l"
        );
        assert_eq!(
            agent.active_pane,
            AgentPane::Prompt,
            "the card keeps the keyboard the whole way round"
        );
    }
    #[test]
    fn tab_wraps_within_a_single_question() {
        let mut agent = make_agent();
        open_question(&mut agent, false);
        for expected in [1, 2, 0] {
            tab(&mut agent);
            assert_eq!(stop(&agent), (0, expected));
        }
        assert_eq!(agent.active_pane, AgentPane::Prompt);
    }
    /// Both Shift+Tab encodings terminals emit walk the answers backwards.
    #[test]
    fn shift_tab_walks_the_answers_backwards() {
        for (code, modifiers) in [
            (KeyCode::BackTab, KeyModifiers::NONE),
            (KeyCode::Tab, KeyModifiers::SHIFT),
        ] {
            let mut agent = make_agent();
            open_two_questions(&mut agent);
            tab(&mut agent);
            assert_eq!(stop(&agent), (0, 1), "parked on the second answer");
            press(&mut agent, code, modifiers);
            assert_eq!(
                stop(&agent),
                (0, 0),
                "Shift+Tab steps back up the answers ({code:?})"
            );
            press(&mut agent, code, modifiers);
            assert_eq!(
                stop(&agent),
                (0, 2),
                "before the first answer, Shift+Tab wraps to the last one ({code:?})"
            );
            assert_eq!(agent.active_pane, AgentPane::Prompt);
        }
    }
    #[test]
    fn tab_from_the_scrollback_focuses_the_card() {
        let mut agent = make_agent();
        open_two_questions(&mut agent);
        agent.active_pane = AgentPane::Scrollback;
        let registry = ActionRegistry::defaults();
        let outcome = agent
            .handle_scrollback_key(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &registry);
        assert!(
            matches!(outcome, InputOutcome::Changed),
            "Tab in the scrollback focuses the card, got {outcome:?}"
        );
        assert_eq!(agent.active_pane, AgentPane::Prompt);
    }
    #[test]
    fn tab_skips_the_free_text_row_when_the_card_has_none() {
        let mut agent = make_agent();
        open_question(&mut agent, true);
        tab(&mut agent);
        assert_eq!(stop(&agent), (0, 1), "two options, so one step");
        tab(&mut agent);
        assert_eq!(
            stop(&agent),
            (0, 0),
            "the last option wraps to the first when there is no free-text row"
        );
    }
    #[test]
    fn esc_unselects_then_parks_focus_in_the_scrollback() {
        let mut agent = make_agent();
        open_two_questions(&mut agent);
        press(&mut agent, KeyCode::Char(' '), KeyModifiers::NONE);
        assert!(
            matches!(qv(&agent).selections[0], QuestionSelection::Single(Some(0))),
            "Space marks the focused answer"
        );
        press(&mut agent, KeyCode::Esc, KeyModifiers::NONE);
        assert!(
            matches!(qv(&agent).selections[0], QuestionSelection::Single(None)),
            "Esc clears the answer"
        );
        assert_eq!(
            agent.active_pane,
            AgentPane::Prompt,
            "clearing an answer must not also move focus"
        );
        press(&mut agent, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(
            agent.active_pane,
            AgentPane::Scrollback,
            "with nothing left to unselect, Esc hands the keyboard to the scrollback"
        );
        assert!(
            agent.question_view.is_some(),
            "the card stays open and answerable"
        );
        let registry = ActionRegistry::defaults();
        let _ = agent
            .handle_scrollback_key(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE), &registry);
        assert_eq!(
            agent.active_pane,
            AgentPane::Prompt,
            "Tab hands the keyboard back to the card"
        );
    }
    #[test]
    fn tab_in_input_mode_stays_with_the_text_field() {
        let mut agent = make_agent();
        open_two_questions(&mut agent);
        press(&mut agent, KeyCode::Char('z'), KeyModifiers::NONE);
        assert_eq!(qv(&agent).focus, QuestionFocus::InputMode);
        tab(&mut agent);
        assert_eq!(
            qv(&agent).focus,
            QuestionFocus::InputMode,
            "Tab must not walk the answers out from under a half-typed answer"
        );
        assert_eq!(agent.active_pane, AgentPane::Prompt);
    }
    /// The reported symptom was the bar promising one thing while Tab did another, so the bar must name the walk at every stop.
    #[test]
    fn shortcut_hints_name_the_answer_walk() {
        let mut agent = make_agent();
        open_two_questions(&mut agent);
        for step in 0..7 {
            let hints = hint_labels(&agent);
            assert!(
                hints.contains(&"next answer".to_string()),
                "step {step}: the bar advertises the answer walk, got {hints:?}"
            );
            tab(&mut agent);
        }
    }
}
/// P152 (e2e lane M #4): keys typed straight through an open permission prompt (the user was writing their next message
/// when the prompt appeared) must not answer it.
#[cfg(test)]
mod p152_permission_typing_guard_tests {
    use super::test_fixtures::make_agent;
    use super::*;
    use agent_client_protocol as acp;
    use std::sync::Arc;
    fn option(id: &str, kind: acp::PermissionOptionKind) -> acp::PermissionOption {
        acp::PermissionOption::new(
            acp::PermissionOptionId::new(Arc::from(id)),
            id.to_string(),
            kind,
        )
    }
    fn setup(agent: &mut AgentView) {
        let mut perm = super::test_fixtures::make_followup_permission_state();
        perm.focus = crate::views::permission_view::PermissionFocus::Options;
        perm.options = vec![
            option(
                fuigo_workspace::permission::ENABLE_ALWAYS_APPROVE_OPTION_ID,
                acp::PermissionOptionKind::AllowOnce,
            ),
            option("allow-always", acp::PermissionOptionKind::AllowAlways),
            option("allow-once", acp::PermissionOptionKind::AllowOnce),
            option("reject-once", acp::PermissionOptionKind::RejectOnce),
        ];
        perm.active_idx = 2;
        agent.permission_queue.push_back(perm);
    }
    fn press(agent: &mut AgentView, code: KeyCode) -> InputOutcome {
        agent.handle_permission_key(&KeyEvent::new(code, KeyModifiers::empty()))
    }
    fn is_select(outcome: &InputOutcome) -> bool {
        matches!(outcome, InputOutcome::Action(Action::PermissionSelect(_)))
    }

    /// The Enter that ends a burst of typed text is held, and so is a digit typed inside the burst.
    #[test]
    fn enter_and_digits_inside_a_typing_burst_answer_nothing() {
        let mut agent = make_agent();
        setup(&mut agent);
        for c in "fix it".chars() {
            assert!(!is_select(&press(&mut agent, KeyCode::Char(c))));
        }
        let digit = press(&mut agent, KeyCode::Char('1'));
        assert!(
            !is_select(&digit),
            "a digit typed inside a burst must not pick a row: {digit:?}"
        );
        // `3` is the allow-once row, which a deliberate digit picks at once; inside the burst it is held.
        let digit = press(&mut agent, KeyCode::Char('3'));
        assert!(
            !is_select(&digit),
            "a digit typed inside a burst must not pick a row: {digit:?}"
        );
        let enter = press(&mut agent, KeyCode::Enter);
        assert!(
            !is_select(&enter),
            "the Enter ending a typed burst must not answer: {enter:?}"
        );
        assert_eq!(agent.permission_queue.len(), 1, "the prompt stays open");
    }

    /// Audit S9-F4: a card that opens while the user is typing in the composer holds the Enter and the digit meant
    /// for the draft, and does not start on a broad grant.
    #[test]
    fn card_opened_inside_composer_typing_holds_enter_and_digit() {
        let mut agent = make_agent();
        let registry = crate::actions::ActionRegistry::defaults();
        for c in "queued".chars() {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty());
            let _ = agent.handle_input(&Event::Key(key), &registry);
        }
        assert!(agent.typed_at.is_some(), "composer typing is recorded");
        setup(&mut agent);
        agent.permission_queue.front_mut().unwrap().active_idx = 1; // the sticky allow-always row
        agent.guard_new_permission_card();
        assert_eq!(
            agent.permission_queue.front().unwrap().active_idx,
            2,
            "the cursor does not start on a broad grant"
        );
        agent.permission_queue.front_mut().unwrap().active_idx = 1;
        let enter = press(&mut agent, KeyCode::Enter);
        assert!(
            !is_select(&enter),
            "the Enter meant for the draft must not answer: {enter:?}"
        );
        let digit = press(&mut agent, KeyCode::Char('3'));
        assert!(
            !is_select(&digit),
            "a digit meant for the draft must not answer: {digit:?}"
        );
        assert_eq!(agent.permission_queue.len(), 1, "the prompt stays open");
    }

    /// Audit S9-F4 controls: no composer typing, or typing long before the card opened, leaves the card as it was.
    #[test]
    fn card_without_recent_composer_typing_answers_normally() {
        for stale in [
            None,
            Instant::now().checked_sub(std::time::Duration::from_secs(5)),
        ] {
            let mut agent = make_agent();
            agent.typed_at = stale;
            setup(&mut agent);
            agent.permission_queue.front_mut().unwrap().active_idx = 1;
            agent.guard_new_permission_card();
            assert_eq!(agent.permission_queue.front().unwrap().active_idx, 1);
            let enter = press(&mut agent, KeyCode::Enter);
            assert!(is_select(&enter), "a deliberate Enter answers: {enter:?}");
        }
    }

    /// A digit never picks the always-approve row (a message starting with `1` must not enable it); it
    /// only moves the cursor there, and a deliberate Enter is still needed.
    #[test]
    fn a_digit_never_picks_the_always_approve_row() {
        let mut agent = make_agent();
        setup(&mut agent);
        let one = press(&mut agent, KeyCode::Char('1'));
        assert!(
            !is_select(&one),
            "digit 1 must not select always-approve: {one:?}"
        );
        assert_eq!(
            agent.permission_queue.front().unwrap().active_idx,
            0,
            "the cursor moves to the row"
        );
        agent.permission_typed_at = None; // the typing window the digit started has passed
        let enter = press(&mut agent, KeyCode::Enter);
        match enter {
            InputOutcome::Action(Action::PermissionSelect(id)) => assert_eq!(
                id.0.as_ref(),
                fuigo_workspace::permission::ENABLE_ALWAYS_APPROVE_OPTION_ID
            ),
            other => panic!("a deliberate Enter on the row selects it, got {other:?}"),
        }
    }

    /// Arrow-key navigation ends a typing burst, so the Enter the held-key notice asks for is honoured.
    #[test]
    fn navigation_ends_a_typing_burst() {
        let mut agent = make_agent();
        setup(&mut agent);
        let _ = press(&mut agent, KeyCode::Backspace);
        let _ = press(&mut agent, KeyCode::Up);
        let enter = press(&mut agent, KeyCode::Enter);
        match enter {
            InputOutcome::Action(Action::PermissionSelect(id)) => {
                assert_eq!(id.0.as_ref(), "allow-always")
            }
            other => panic!("Enter after deliberate navigation answers, got {other:?}"),
        }
    }

    /// A burst typed at one card does not hold keys on the next card.
    #[test]
    fn a_burst_belongs_to_its_card() {
        let mut agent = make_agent();
        setup(&mut agent);
        let _ = press(&mut agent, KeyCode::Char('h'));
        let first_id = agent.permission_queue.front().unwrap().id;
        let _ = agent.permission_queue.pop_front();
        setup(&mut agent);
        agent.permission_queue.front_mut().unwrap().id = first_id + 1;
        let enter = press(&mut agent, KeyCode::Enter);
        assert!(
            is_select(&enter),
            "a new card is not inside the old burst: {enter:?}"
        );
    }

    /// A digit never picks an "allow always" row either (a sentence starting with `2` must not grant all
    /// edits for the session); it only moves the cursor.
    #[test]
    fn a_digit_never_picks_an_allow_always_row() {
        let mut agent = make_agent();
        setup(&mut agent);
        let two = press(&mut agent, KeyCode::Char('2'));
        assert!(
            !is_select(&two),
            "digit 2 must not select allow-always: {two:?}"
        );
        assert_eq!(
            agent.permission_queue.front().unwrap().active_idx,
            1,
            "the cursor moves to the row"
        );
    }

    /// `1 line`, Backspace, Enter grants nothing. The text after the digit is feedback on the reject row
    /// (W-TUI-35), and Enter immediately rejects with the edited text.
    #[test]
    fn typed_text_after_a_digit_never_grants_broadly() {
        let mut agent = make_agent();
        setup(&mut agent);
        for c in "1 line".chars() {
            assert!(!is_select(&press(&mut agent, KeyCode::Char(c))));
        }
        assert_eq!(
            agent.permission_queue.front().unwrap().active_idx,
            3,
            "typing leaves the reject row focused"
        );
        let _ = press(&mut agent, KeyCode::Backspace);
        match press(&mut agent, KeyCode::Enter) {
            InputOutcome::Action(Action::PermissionFollowup(text)) => assert_eq!(text, " lin"),
            other => panic!("Enter must reject with the text, got {other:?}"),
        }
    }

    /// `1`, Backspace, Enter grants nothing broad: Backspace is typing even with no burst running, so it
    /// takes the cursor off the always-approve row the digit focused, and the Enter right after it is held.
    #[test]
    fn a_digit_then_backspace_never_grants_broadly() {
        let mut agent = make_agent();
        setup(&mut agent);
        let _ = press(&mut agent, KeyCode::Char('1'));
        assert_eq!(agent.permission_queue.front().unwrap().active_idx, 0);
        let _ = press(&mut agent, KeyCode::Backspace);
        assert_eq!(
            agent.permission_queue.front().unwrap().active_idx,
            2,
            "Backspace leaves allow-once focused"
        );
        let enter = press(&mut agent, KeyCode::Enter);
        assert!(
            !is_select(&enter),
            "the Enter right after editing is held: {enter:?}"
        );
    }

    /// Fable P152 MEDIUM: `1`, Enter typed as a one-character message grants nothing broad. The digit moves the
    /// cursor onto the always-approve row and starts the typing window, so the Enter right after it is held; once the
    /// window has passed, a deliberate Enter on the row still selects it.
    #[test]
    fn a_digit_then_enter_inside_the_window_grants_nothing_broad() {
        let mut agent = make_agent();
        setup(&mut agent);
        let _ = press(&mut agent, KeyCode::Char('1'));
        assert_eq!(agent.permission_queue.front().unwrap().active_idx, 0);
        let enter = press(&mut agent, KeyCode::Enter);
        assert!(
            !is_select(&enter),
            "the Enter right after a digit on a broad grant is held: {enter:?}"
        );
        assert_eq!(agent.permission_queue.len(), 1, "the prompt stays open");
        agent.permission_typed_at = None; // the window has passed
        match press(&mut agent, KeyCode::Enter) {
            InputOutcome::Action(Action::PermissionSelect(id)) => assert_eq!(
                id.0.as_ref(),
                fuigo_workspace::permission::ENABLE_ALWAYS_APPROVE_OPTION_ID
            ),
            other => panic!("a deliberate Enter after the window selects the row, got {other:?}"),
        }
    }

    /// A digit on a narrow row still answers at once and starts no window (only broad rows need the pause).
    #[test]
    fn a_digit_on_a_narrow_row_starts_no_window() {
        let mut agent = make_agent();
        setup(&mut agent);
        let three = press(&mut agent, KeyCode::Char('3'));
        assert!(
            is_select(&three),
            "a deliberate digit on allow-once answers: {three:?}"
        );
        assert!(agent.permission_typed_at.is_none());
    }

    /// Ctrl+K moves rows, so it ends a burst like the arrow keys do.
    #[test]
    fn ctrl_navigation_ends_a_typing_burst() {
        let mut agent = make_agent();
        setup(&mut agent);
        let _ = press(&mut agent, KeyCode::Backspace);
        let _ =
            agent.handle_permission_key(&KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        match press(&mut agent, KeyCode::Enter) {
            InputOutcome::Action(Action::PermissionSelect(id)) => {
                assert_eq!(id.0.as_ref(), "allow-always")
            }
            other => panic!("Enter after Ctrl+K navigation answers, got {other:?}"),
        }
    }

    /// Without preceding typing, Enter and digits answer as before (the guard holds only typed-through keys).
    #[test]
    fn deliberate_enter_and_digit_still_answer() {
        let mut agent = make_agent();
        setup(&mut agent);
        let enter = press(&mut agent, KeyCode::Enter);
        match enter {
            InputOutcome::Action(Action::PermissionSelect(id)) => {
                assert_eq!(id.0.as_ref(), "allow-once")
            }
            other => panic!("a deliberate Enter answers the focused row, got {other:?}"),
        }
        let mut agent = make_agent();
        setup(&mut agent);
        let _ = press(&mut agent, KeyCode::Down);
        let digit = press(&mut agent, KeyCode::Char('3'));
        assert!(
            is_select(&digit),
            "navigation is not typing; a digit answers: {digit:?}"
        );
    }
}
