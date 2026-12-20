//! Cards on short terminals, and keys, pastes and clicks while a card is open (W-TUI-04, 12, 30, 35, 54, 121; W-SEC-11, 17).

use super::test_fixtures::{
    make_agent, make_followup_permission_state, make_plan_approval_view_state,
};
use super::{AgentView, AppRenderParams, BannerSlotParams};
use crate::actions::ActionRegistry;
use crate::app::actions::Action;
use crate::app::app_view::InputOutcome;
use crate::views::permission_view::{PermissionFocus, PermissionViewState};
use crate::views::prompt_widget::StashedPrompt;
use crate::views::question_view::{QuestionFocus, QuestionSelection, QuestionViewState};
use agent_client_protocol as acp;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};
use fuigo_workspace::permission::bash_command_splitting::BashCommandHighlights;
use ratatui::layout::Rect;
use std::time::{Duration, Instant};

const COMMAND: &str = "rm -rf build";

fn draw(agent: &mut AgentView, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    agent.draw(
        area,
        &mut buf,
        &ActionRegistry::defaults(),
        &mut crate::scrollback::render::ScratchBuffer::new(),
        None,
        false,
        BannerSlotParams::none(),
        &crate::app::bundle::BundleState::default(),
        false,
        false,
        &mut Vec::new(),
        AppRenderParams::default(),
    );
    (0..height)
        .map(|y| {
            (0..width)
                .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()))
                .collect::<String>()
                + "\n"
        })
        .collect()
}

fn key(agent: &mut AgentView, code: KeyCode, modifiers: KeyModifiers) -> InputOutcome {
    agent.handle_input(
        &Event::Key(KeyEvent::new(code, modifiers)),
        &ActionRegistry::defaults(),
    )
}

fn press(agent: &mut AgentView, code: KeyCode) -> InputOutcome {
    key(agent, code, KeyModifiers::NONE)
}

/// Let the typing window and the reaction time pass.
fn pause(agent: &mut AgentView) {
    let before = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
    let back = |at: &mut Instant| *at = (*at).min(before);
    agent.typed_at.iter_mut().for_each(back);
    agent.pattern_opened_at.iter_mut().for_each(back);
    agent.geometry_at.iter_mut().for_each(back);
    agent.painted_card.iter_mut().for_each(|(_, at)| back(at));
    agent.composer_key_at.iter_mut().for_each(back);
    agent
        .permission_typed_at
        .iter_mut()
        .for_each(|(_, at)| back(at));
}

/// Let the reaction time after the card's paint pass, and nothing else: the typing window stays open.
fn settle(agent: &mut AgentView) {
    let before = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
    agent
        .painted_card
        .iter_mut()
        .for_each(|(_, at)| *at = (*at).min(before));
    agent
        .geometry_at
        .iter_mut()
        .for_each(|at| *at = (*at).min(before));
}

fn type_text(agent: &mut AgentView, text: &str) {
    for c in text.chars() {
        press(agent, KeyCode::Char(c));
    }
}

fn selected(outcome: &InputOutcome) -> Option<&str> {
    match outcome {
        InputOutcome::Action(Action::PermissionSelect(id)) => Some(id.0.as_ref()),
        _ => None,
    }
}

fn card(id: usize, options: &[(&str, acp::PermissionOptionKind)]) -> PermissionViewState {
    let mut perm = make_followup_permission_state();
    perm.id = id;
    perm.focus = PermissionFocus::Options;
    perm.title = "Clean the tree".into();
    perm.options = options
        .iter()
        .map(|(id, kind)| {
            acp::PermissionOption::new(
                acp::PermissionOptionId::new(std::sync::Arc::from(*id)),
                format!("label {id}"),
                *kind,
            )
        })
        .collect();
    perm
}

use acp::PermissionOptionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce};
const PLAIN: [(&str, acp::PermissionOptionKind); 3] = [
    ("always", AllowAlways),
    ("once", AllowOnce),
    ("no", RejectOnce),
];
const SIX: [(&str, acp::PermissionOptionKind); 6] = [
    ("one", AllowOnce),
    ("two", AllowOnce),
    ("three", AllowOnce),
    ("four", AllowOnce),
    ("five", AllowOnce),
    ("six", RejectOnce),
];

fn bash(mut perm: PermissionViewState) -> PermissionViewState {
    perm.bash_command_raw = Some(COMMAND.into());
    perm.bash_highlights = Some(BashCommandHighlights {
        prefix: vec![],
        highlighted_words: COMMAND.split(' ').map(String::from).collect(),
        suffix: vec![],
    });
    perm.bash_selection_count = 2;
    perm.bash_deny_selection_count = 2;
    perm
}

fn questions(agent: &mut AgentView, prompts: &[&str]) {
    let questions = prompts
        .iter()
        .map(|prompt| Question {
            question: (*prompt).into(),
            options: ["Alpha", "Beta"]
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
        })
        .collect();
    agent.question_view = Some(QuestionViewState::new(
        "tc".into(),
        questions,
        StashedPrompt::default(),
    ));
}

/// The design's M1 sweep: no state of the agent view panics at any height, freshly drawn or on a terminal being shrunk.
#[test]
fn every_card_state_draws_at_every_height() {
    type Setup = fn(&mut AgentView);
    let states: [(&str, Setup); 10] = [
        ("idle", |_| {}),
        ("question", |a| questions(a, &["Which?"])),
        ("typed answer", |a| {
            questions(a, &["Which?"]);
            press(a, KeyCode::Char('z'));
            a.prompt.set_text(&"long answer ".repeat(34));
        }),
        ("permission", |a| {
            a.permission_queue.push_back(bash(card(1, &SIX)));
        }),
        ("permission feedback", |a| {
            let mut perm = bash(card(1, &SIX));
            perm.focus = PermissionFocus::FollowupInput;
            perm.active_idx = 5;
            a.permission_queue.push_back(perm);
            a.prompt.set_text(&"long answer ".repeat(34));
        }),
        ("plan approval", |a| {
            a.plan_approval_view = Some(make_plan_approval_view_state());
        }),
        ("mcp input", |a| {
            let request = serde_json::from_value(serde_json::json!({
                "sessionId": "s", "toolCallId": "t", "elicitationId": "e", "serverName": "srv", "message": "Fill in", "mode": "form",
                "requestedSchema": {"type": "object", "properties": {
                    "name": {"type": "string"}, "other": {"type": "string"}, "flag": {"type": "boolean"}}}
            }))
            .expect("elicitation request");
            a.elicitation_view = Some(
                crate::views::elicitation_view::ElicitationViewState::from_request(
                    request, None, None,
                ),
            );
        }),
        ("file picker", |a| {
            a.prompt.set_text("@s");
            a.prompt.textarea.set_cursor(2);
            let context = crate::views::file_search::context::detect("@s", 2).unwrap();
            let results = ["src", "scripts", "static"]
                .into_iter()
                .map(|path| fuigo_workspace::file_system::FuzzyMatchResult {
                    path: nucleo::Utf32String::from(path),
                    score: 100,
                    indices: vec![],
                    is_dir: true,
                })
                .collect();
            a.prompt.file_search.set_test_state(context, results, 1);
        }),
        ("slash menu", |a| type_text(a, "/")),
        ("history", |a| {
            let history = [(); 12].map(|()| crate::views::history_search::HistoryEntry {
                text: "earlier prompt".into(),
            });
            let _ = a.prompt.history_search.activate_browse(&history, "");
        }),
    ];
    let mut failed = vec![];
    for (name, setup) in states {
        for width in (0..=12).chain([40, 70, 120]) {
            let mut shrinking = make_agent();
            setup(&mut shrinking);
            for height in (0..=20).rev() {
                let mut fresh = make_agent();
                setup(&mut fresh);
                for (how, agent) in [("fresh", &mut fresh), ("shrunk", &mut shrinking)] {
                    let drawn = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        draw(agent, width, height);
                    }));
                    if drawn.is_err() {
                        failed.push(format!("{name} {width}x{height} {how}"));
                    }
                }
            }
        }
    }
    assert!(failed.is_empty(), "{} panicked: {failed:?}", failed.len());
}

/// W-SEC-17: on a short terminal the options scroll with the cursor, and only a row that is on the screen can be chosen.
#[test]
fn a_short_permission_card_scrolls_and_answers_only_painted_rows() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &SIX));
    let screen = draw(&mut agent, 70, 6);
    assert!(screen.contains("label one"), "{screen}");
    assert!(!screen.contains("label six"), "{screen}");
    assert!(
        screen.contains(crate::glyphs::timeline_chevron_down()),
        "more rows below: {screen}"
    );
    assert_eq!(selected(&press(&mut agent, KeyCode::Char('5'))), None);
    for _ in 0..4 {
        press(&mut agent, KeyCode::Down);
        draw(&mut agent, 70, 6);
    }
    let screen = draw(&mut agent, 70, 6);
    assert!(screen.contains("label five"), "{screen}");
    assert!(!screen.contains("label one"), "{screen}");
    assert!(
        screen.contains(crate::glyphs::timeline_chevron_up()),
        "more rows above: {screen}"
    );
    // A click lands on the row shown there.
    let row = screen
        .lines()
        .position(|l| l.contains("label five"))
        .unwrap();
    assert_eq!(agent.permission_item_at(10, row as u16), Some(4));
    assert_eq!(
        selected(&press(&mut agent, KeyCode::Char('1'))),
        None,
        "off screen"
    );
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), Some("five"));
}

/// No option is on the screen without the command it would allow, at any height; and a key never picks an unseen row.
#[test]
fn an_option_is_never_shown_without_its_command() {
    for height in 1..=20 {
        for label in [None, Some("Subagent \"x\" (general):".to_string())] {
            let mut agent = make_agent();
            let mut perm = bash(card(1, &SIX));
            perm.subagent_label = label;
            agent.permission_queue.push_back(perm);
            let screen = draw(&mut agent, 70, height);
            assert!(
                height < 6 || screen.contains("label "),
                "{height}: {screen}"
            );
            if screen.contains("label ") {
                assert!(screen.contains(COMMAND), "height {height}: {screen}");
            } else {
                assert_eq!(
                    selected(&press(&mut agent, KeyCode::Enter)),
                    None,
                    "{height}"
                );
                assert_eq!(
                    selected(&press(&mut agent, KeyCode::Char('1'))),
                    None,
                    "{height}"
                );
            }
        }
    }
}

/// The card is drawn again after the next key, so a key that arrives before its first frame answers nothing.
#[test]
fn a_card_that_was_never_painted_is_not_answered() {
    let mut agent = make_agent();
    let mut perm = card(1, &PLAIN);
    perm.active_idx = 1;
    agent.permission_queue.push_back(perm);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None);
    assert_eq!(selected(&press(&mut agent, KeyCode::Char('2'))), None);
    // A frame without the card does not count either.
    agent.permission_queue.clear();
    draw(&mut agent, 70, 20);
    agent.permission_queue.push_back(card(1, &PLAIN));
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Char('2'))), None);
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    assert_eq!(
        selected(&press(&mut agent, KeyCode::Char('2'))),
        Some("once")
    );
    draw(&mut agent, 80, 30);
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), Some("once"));
}

/// W-TUI-35: text typed on the card is feedback to the agent, from any row, and Enter sends it as a rejection.
#[test]
fn text_typed_on_a_permission_card_becomes_feedback() {
    for text in ["just use cargo clean", "explain 2 things", "keep it", "<b>"] {
        let mut agent = make_agent();
        agent.vim_mode = false;
        agent.permission_queue.push_back(card(1, &PLAIN));
        type_text(&mut agent, text);
        assert_eq!(agent.prompt.text(), text);
        match press(&mut agent, KeyCode::Enter) {
            InputOutcome::Action(Action::PermissionFollowup(sent)) => assert_eq!(sent, text),
            other => panic!("{text}: {other:?}"),
        }
    }
    let mut agent = make_agent();
    agent.vim_mode = true;
    agent.permission_queue.push_back(card(1, &PLAIN));
    press(&mut agent, KeyCode::Char('j'));
    let perm = agent.permission_queue.front().unwrap();
    assert_eq!((perm.active_idx, perm.focus), (1, PermissionFocus::Options));
}

/// With no reject row there is nowhere to send text: it is dropped and nothing is answered.
#[test]
fn text_on_a_card_with_no_reject_row_answers_nothing() {
    let mut agent = make_agent();
    agent.vim_mode = false;
    agent
        .permission_queue
        .push_back(card(1, &[("once", AllowOnce), ("never", RejectAlways)]));
    type_text(&mut agent, "just do it");
    assert!(matches!(
        press(&mut agent, KeyCode::Enter),
        InputOutcome::Changed
    ));
    assert_eq!(agent.prompt.text(), "");
    assert_eq!(
        agent.permission_queue.front().unwrap().focus,
        PermissionFocus::Options
    );
}

/// The end of a message the user was typing when the card opened can only reject with feedback.
#[test]
fn a_message_the_card_interrupted_rejects_on_its_own_enter() {
    let mut agent = make_agent();
    type_text(&mut agent, "x");
    agent.prompt.set_text("");
    agent.permission_queue.push_back(card(1, &PLAIN));
    agent.guard_new_permission_card();
    draw(&mut agent, 70, 20);
    settle(&mut agent);
    type_text(&mut agent, "the tests");
    assert_eq!(agent.prompt.text(), "the tests");
    assert!(matches!(
        press(&mut agent, KeyCode::Enter),
        InputOutcome::Action(Action::PermissionFollowup(text)) if text == "the tests"
    ));
}

/// `e` opens the always-allow pattern editor: a message that begins with `e` must not save a pattern.
#[test]
fn a_message_beginning_with_e_saves_no_pattern() {
    let mut agent = make_agent();
    let options = [
        ("allow-always-command", AllowAlways),
        ("once", AllowOnce),
        ("no", RejectOnce),
    ];
    agent.permission_queue.push_back(bash(card(1, &options)));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    type_text(&mut agent, "explain this");
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None);
    assert_eq!(agent.prompt.text(), "explain this", "it is feedback");
    assert!(agent.permission_pattern_edit.is_none());
    pause(&mut agent);
    draw(&mut agent, 70, 20);
    assert!(matches!(
        press(&mut agent, KeyCode::Enter),
        InputOutcome::Action(Action::PermissionFollowup(_))
    ));

    // On a card with no reject row the text has nowhere to go: no pattern, no answer.
    let mut agent = make_agent();
    agent
        .permission_queue
        .push_back(bash(card(1, &options[..2])));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    type_text(&mut agent, "explain");
    assert!(agent.permission_pattern_edit.is_none());
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None);

    // A deliberate edit is confirmed by one Enter, once the changed pattern is on the screen.
    let mut agent = make_agent();
    agent.permission_queue.push_back(bash(card(1, &options)));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    press(&mut agent, KeyCode::Char('e'));
    pause(&mut agent);
    press(&mut agent, KeyCode::Char('s'));
    press(&mut agent, KeyCode::Home);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None, "unseen");
    let screen = draw(&mut agent, 70, 20);
    assert!(screen.contains("rm -rf builds"), "{screen}");
    pause(&mut agent);
    assert_eq!(
        selected(&press(&mut agent, KeyCode::Enter)),
        Some("allow-always-command")
    );
}

/// W-SEC-11: the key after the one that answered card 1 does not answer card 2, queued or just arriving.
#[test]
fn the_key_after_an_answer_does_not_answer_the_next_card() {
    for first in [KeyCode::Char('2'), KeyCode::Enter] {
        for queued in [true, false] {
            let case = format!("{first:?} queued={queued}");
            let mut agent = make_agent();
            let mut one = card(1, &PLAIN);
            one.active_idx = 1;
            agent.permission_queue.push_back(one);
            draw(&mut agent, 70, 20);
            pause(&mut agent);
            let two = card(2, &PLAIN);
            if queued {
                agent.permission_queue.push_back(two);
                assert_eq!(selected(&press(&mut agent, first)), Some("once"), "{case}");
                agent.permission_queue.pop_front();
                crate::app::dispatch::resolve_permission_queue_transition(&mut agent);
            } else {
                assert_eq!(selected(&press(&mut agent, first)), Some("once"), "{case}");
                agent.permission_queue.pop_front();
                agent.permission_queue.push_back(two);
                agent.guard_new_permission_card();
            }
            draw(&mut agent, 70, 20);
            assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None, "{case}");
            assert_eq!(
                selected(&press(&mut agent, KeyCode::Char('2'))),
                None,
                "{case}"
            );
            if first != KeyCode::Enter {
                let perm = agent.permission_queue.front().unwrap();
                assert_eq!(perm.active_idx, 1, "{case}: off the broad grant");
            }
        }
    }
}

fn answer(agent: &AgentView, tab: usize) -> (Option<usize>, String) {
    let qv = agent.question_view.as_ref().expect("open card");
    let Some(QuestionSelection::Single(sel)) = qv.selections.get(tab) else {
        panic!("single choice");
    };
    (*sel, agent.prompt.text().to_string())
}

fn typing_answer(agent: &AgentView) -> bool {
    agent.question_view.as_ref().unwrap().focus == QuestionFocus::InputMode
}

/// W-TUI-54: a paste on the answer rows is the answer.
#[test]
fn a_paste_on_a_question_card_becomes_the_answer() {
    let mut agent = make_agent();
    questions(&mut agent, &["Which?"]);
    agent.handle_input(
        &Event::Paste("because of b".into()),
        &ActionRegistry::defaults(),
    );
    assert!(typing_answer(&agent));
    assert_eq!(answer(&agent, 0), (None, "because of b".into()));
}

/// W-TUI-54: a card that opens over the message being typed takes the rest of it as text; no letter picks an option, and
/// the Enter that ends the message does not submit.
#[test]
fn typing_that_a_question_card_interrupted_is_text() {
    let mut agent = make_agent();
    type_text(&mut agent, "x");
    agent.prompt.set_text("");
    questions(&mut agent, &["Which?"]);
    type_text(&mut agent, "bad idea");
    assert!(typing_answer(&agent));
    assert_eq!(answer(&agent, 0), (None, "bad idea".into()));
    assert!(matches!(
        press(&mut agent, KeyCode::Enter),
        InputOutcome::Changed
    ));
    press(&mut agent, KeyCode::Enter);
    assert!(agent.question_view.is_some(), "held down, still held");
    pause(&mut agent);
    press(&mut agent, KeyCode::Enter);
    assert!(agent.question_view.is_none(), "submitted");
}

/// W-TUI-54: a word typed on an idle card is text from its second key on, with the keys that only moved the cursor kept.
#[test]
fn a_word_typed_on_a_question_card_is_a_typed_answer() {
    let mut agent = make_agent();
    questions(&mut agent, &["Which?"]);
    type_text(&mut agent, "just do b");
    assert_eq!(answer(&agent, 0), (None, "just do b".into()));
}

/// One deliberate key still picks, repeated navigation and digits still work, and the Enter after a pick is held.
#[test]
fn deliberate_keys_on_a_question_card_still_work() {
    let mut agent = make_agent();
    questions(&mut agent, &["First?", "Second?", "Third?"]);
    press(&mut agent, KeyCode::Char('2'));
    let qv = agent.question_view.as_ref().unwrap();
    assert_eq!(qv.active_tab, 1);
    press(&mut agent, KeyCode::Enter);
    assert_eq!(
        agent.question_view.as_ref().unwrap().active_tab,
        1,
        "the Enter after a pick is held"
    );

    let mut agent = make_agent();
    questions(&mut agent, &["First?", "Second?", "Third?"]);
    type_text(&mut agent, "12");
    let qv = agent.question_view.as_ref().unwrap();
    assert_eq!(qv.active_tab, 2);
    assert!(matches!(
        qv.selections[1],
        QuestionSelection::Single(Some(1))
    ));
    type_text(&mut agent, "jkj");
    assert!(!typing_answer(&agent));
    assert_eq!(agent.question_view.as_ref().unwrap().cursor(), 1);
}

/// W-TUI-12: the second Ctrl+C within a second offers to quit; it does not cancel the queued prompt that just started.
#[test]
fn a_second_ctrl_c_within_a_second_offers_to_quit() {
    let mut agent = make_agent();
    let ctrl_c = |agent: &mut AgentView| key(agent, KeyCode::Char('c'), KeyModifiers::CONTROL);
    agent.session.state = crate::app::agent::AgentState::TurnRunning;
    assert!(matches!(
        ctrl_c(&mut agent),
        InputOutcome::Action(Action::CancelTurn)
    ));
    // The cancel landed and the next queued prompt is running.
    agent.session.state = crate::app::agent::AgentState::TurnRunning;
    assert!(matches!(
        ctrl_c(&mut agent),
        InputOutcome::Action(Action::Quit)
    ));
}

/// W-TUI-121: Esc on an empty composer takes the last queued prompt back, with a turn running or not.
#[test]
fn esc_on_an_empty_composer_takes_the_last_queued_prompt_back() {
    use crate::app::agent::AgentState;
    for state in [AgentState::Idle, AgentState::TurnRunning] {
        let mut agent = make_agent();
        agent.session.state = state;
        agent.session.enqueue_prompt("first".into());
        agent.session.enqueue_prompt("second".into());
        assert!(matches!(
            press(&mut agent, KeyCode::Esc),
            InputOutcome::Changed
        ));
        assert_eq!(agent.prompt.text(), "second");
        assert_eq!(agent.session.queue_len(), 1);
    }
}

/// W-TUI-30: with a permission card open, the link modifier and a click opens a link in the transcript; a plain click
/// does not, and neither answers the card.
#[test]
#[cfg_attr(
    target_os = "macos",
    ignore = "macOS terminals open links on their own modifier click"
)]
fn a_modified_click_opens_a_link_behind_a_permission_card() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    if super::has_native_link_hover() {
        eprintln!("skipped: this terminal opens links itself");
        return;
    }
    for (modifiers, opens) in [(KeyModifiers::CONTROL, true), (KeyModifiers::NONE, false)] {
        let mut agent = make_agent();
        agent.permission_queue.push_back(card(1, &PLAIN));
        draw(&mut agent, 80, 30);
        pause(&mut agent);
        let mut overlay = crate::render::osc8::LinkOverlay::new();
        overlay.push(crate::render::osc8::OverlayLink {
            screen_row: 2,
            col_start: 0,
            col_end: 10,
            target: crate::render::osc8::LinkTarget::Url(std::sync::Arc::from("https://a.b")),
            presentation: crate::render::osc8::LinkPresentation::Opaque,
            id: Some(1),
        });
        agent.visible_link_map.rebuild(1, &overlay, vec![]);
        let mut send = |kind| {
            agent.handle_input(
                &Event::Mouse(MouseEvent {
                    kind,
                    column: 4,
                    row: 2,
                    modifiers,
                }),
                &ActionRegistry::defaults(),
            )
        };
        send(MouseEventKind::Down(MouseButton::Left));
        let up = send(MouseEventKind::Up(MouseButton::Left));
        assert_eq!(
            matches!(up, InputOutcome::Action(Action::OpenLink(_))),
            opens,
            "{up:?}"
        );
        assert_eq!(agent.permission_queue.len(), 1);
    }
}

fn click(agent: &mut AgentView, screen: &str, label: &str) -> InputOutcome {
    let row = screen.lines().position(|l| l.contains(label)).unwrap();
    agent.handle_input(
        &Event::Mouse(crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 10,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        }),
        &ActionRegistry::defaults(),
    )
}

/// W-SEC-11: whatever had the keyboard before a permission card, the key or click meant for it answers nothing, not even
/// held down or after a move, and a deliberate answer still works after a pause.
#[test]
fn a_permission_card_is_not_answered_by_input_meant_for_what_was_there_before() {
    type Setup = fn(&mut AgentView);
    let before: [(&str, Setup); 5] = [
        ("composer", |_| {}),
        ("question", |a| questions(a, &["Which?", "And?"])),
        ("stop panel", |a| {
            crate::minimal_api::open_test_cancel_turn(a)
        }),
        ("plan", |a| {
            a.plan_approval_view = Some(make_plan_approval_view_state());
        }),
        ("card", |a| a.permission_queue.push_back(card(1, &PLAIN))),
    ];
    for (name, setup) in before {
        let mut agent = make_agent();
        setup(&mut agent);
        draw(&mut agent, 70, 24);
        press(&mut agent, KeyCode::Down);
        agent.permission_queue.clear();
        let mut perm = card(2, &PLAIN);
        perm.active_idx = 0;
        agent.permission_queue.push_back(perm);
        assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None, "{name}");
        let screen = draw(&mut agent, 70, 24);
        for code in [KeyCode::Enter, KeyCode::Down] {
            assert_eq!(selected(&press(&mut agent, code)), None, "{name}");
        }
        // The cursor is now on the reject row, and a reject is never held (R-325)
        assert_eq!(
            selected(&press(&mut agent, KeyCode::Enter)),
            Some("no"),
            "{name}"
        );
        for _ in 0..3 {
            let outcome = click(&mut agent, &screen, "label once");
            assert_eq!(selected(&outcome), None, "{name}");
        }
        assert_eq!(
            selected(&press(&mut agent, KeyCode::Char('2'))),
            None,
            "{name}"
        );
        pause(&mut agent);
        assert_eq!(
            selected(&press(&mut agent, KeyCode::Char('2'))),
            Some("once"),
            "{name}"
        );
    }
}

/// A subagent's full-screen view covers the card: what was typed there does not answer the card when it is back.
#[test]
fn a_card_a_subagent_view_covered_is_not_answered_until_it_is_back_on_the_screen() {
    let mut agent = make_agent();
    let mut perm = card(1, &PLAIN);
    perm.active_idx = 1;
    agent.permission_queue.push_back(perm);
    draw(&mut agent, 70, 20);
    agent.active_subagent = Some("child".into());
    draw(&mut agent, 70, 20);
    press(&mut agent, KeyCode::Char('x'));
    agent.active_subagent = None;
    agent.prompt.set_text("");
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None, "hidden");
    draw(&mut agent, 70, 20);
    assert_eq!(
        selected(&press(&mut agent, KeyCode::Enter)),
        None,
        "at once"
    );
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), Some("once"));
}

/// The other way round: the double-click that answered a permission card does not answer the card under it.
#[test]
fn the_click_after_an_answer_does_not_answer_the_next_card() {
    let mut agent = make_agent();
    questions(&mut agent, &["Which?"]);
    agent.permission_queue.push_back(card(1, &PLAIN));
    agent.permission_queue.push_back(card(2, &PLAIN));
    let screen = draw(&mut agent, 70, 24);
    pause(&mut agent);
    click(&mut agent, &screen, "label once");
    assert_eq!(
        selected(&click(&mut agent, &screen, "label once")),
        Some("once")
    );
    agent.permission_queue.pop_front();
    crate::app::dispatch::resolve_permission_queue_transition(&mut agent);
    let screen = draw(&mut agent, 70, 24);
    for _ in 0..4 {
        assert_eq!(selected(&click(&mut agent, &screen, "label once")), None);
    }
    agent.permission_queue.pop_front();
    crate::app::dispatch::resolve_permission_queue_transition(&mut agent);
    let screen = draw(&mut agent, 70, 24);
    click(&mut agent, &screen, "Alpha");
    press(&mut agent, KeyCode::Enter);
    assert!(agent.question_view.is_some(), "still open");
}

/// A card the user stepped out of and came back to is one they have seen: `j` moves at once.
#[test]
fn a_parked_card_takes_keys_at_once_when_the_user_comes_back() {
    let mut agent = make_agent();
    type_text(&mut agent, "x");
    agent.prompt.set_text("");
    questions(&mut agent, &["Which?"]);
    draw(&mut agent, 70, 24);
    settle(&mut agent);
    press(&mut agent, KeyCode::Esc);
    assert!(agent.parked_card().is_some());
    press(&mut agent, KeyCode::Tab);
    press(&mut agent, KeyCode::Char('j'));
    assert!(!typing_answer(&agent));
    assert_eq!(agent.question_view.as_ref().unwrap().cursor(), 1);
}

/// W-SEC-17: a rule is saved only as it was read: not when it is cut off, not when it changed since the last frame. The
/// pattern editor shows a long pattern whole.
#[test]
fn a_rule_is_saved_only_when_all_of_it_was_shown() {
    let words = "cargo test --workspace --all-features --no-fail-fast --package one";
    let make = || {
        let mut perm = card(
            1,
            &[("allow-always-command", AllowAlways), ("no", RejectOnce)],
        );
        let meta = serde_json::to_value(fuigo_workspace::permission::BashCommandPermission {
            prompt_prefix: "Always allow:".into(),
        });
        perm.options[0].meta = meta.ok().and_then(|v| v.as_object().cloned());
        perm.bash_command_raw = Some(words.into());
        perm.bash_highlights = Some(BashCommandHighlights {
            prefix: vec![],
            highlighted_words: words.split(' ').map(String::from).collect(),
            suffix: vec![],
        });
        perm.bash_selection_count = 7;
        perm.bash_deny_selection_count = 7;
        perm
    };
    let rule = Some("allow-always-command");
    let mut agent = make_agent();
    agent.permission_queue.push_back(make());
    draw(&mut agent, 60, 24);
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None, "cut");
    draw(&mut agent, 120, 24);
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), rule);

    agent
        .permission_queue
        .front_mut()
        .unwrap()
        .bash_selection_count = 2;
    assert_eq!(
        selected(&press(&mut agent, KeyCode::Enter)),
        None,
        "changed"
    );
    pause(&mut agent);
    draw(&mut agent, 120, 24);
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), rule);

    pause(&mut agent);
    press(&mut agent, KeyCode::Char('e'));
    pause(&mut agent);
    draw(&mut agent, 40, 24);
    let screen = draw(&mut agent, 40, 24);
    let plain = |text: &str| text.replace(|c: char| !c.is_ascii_alphanumeric(), "");
    let shown = plain(&screen);
    // The command above is cut short, the pattern is not
    assert_eq!(shown.matches(&plain(words)).count(), 1, "{screen}");
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), rule);
}

/// Nobody is stuck on a terminal too small for an option: the card says so, text still rejects, Ctrl+C still cancels.
#[test]
fn a_card_with_no_room_for_an_option_can_still_be_refused() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(bash(card(1, &PLAIN)));
    let screen = draw(&mut agent, 70, 4);
    assert!(!screen.contains("label "), "{screen}");
    assert!(screen.contains("Ctrl+C"), "{screen}");
    type_text(&mut agent, "no thanks");
    assert!(matches!(
        press(&mut agent, KeyCode::Enter),
        InputOutcome::Action(Action::PermissionFollowup(text)) if text == "no thanks"
    ));
    assert!(matches!(
        key(&mut agent, KeyCode::Char('c'), KeyModifiers::CONTROL),
        InputOutcome::Action(Action::PermissionCancel)
    ));
}

/// The letters that pick options 10 to 15 also begin words: a letter only moves the cursor there.
#[test]
fn a_letter_on_a_long_question_card_does_not_submit_the_first_letter_of_a_sentence() {
    let long = |agent: &mut AgentView| {
        questions(agent, &["Which?"]);
        let options = &mut agent.question_view.as_mut().unwrap().questions[0].options;
        let option = options[0].clone();
        options.resize(12, option);
    };
    let mut agent = make_agent();
    long(&mut agent);
    type_text(&mut agent, "bad idea");
    assert_eq!(answer(&agent, 0), (None, "bad idea".into()));

    let mut agent = make_agent();
    long(&mut agent);
    press(&mut agent, KeyCode::Char('b'));
    assert_eq!(agent.question_view.as_ref().unwrap().cursor(), 10);
}

/// Without vim mode `j` and `k` are letters, also on a card that has no reject row.
#[test]
fn j_and_k_move_only_in_vim_mode() {
    for (vim, want) in [(false, 0), (true, 1)] {
        let mut agent = make_agent();
        agent.vim_mode = vim;
        agent.permission_queue.push_back(card(1, &SIX[..2]));
        draw(&mut agent, 70, 20);
        pause(&mut agent);
        press(&mut agent, KeyCode::Char('j'));
        assert_eq!(agent.permission_queue[0].active_idx, want);
    }
}

/// Hand the agent an input that the app read at `at`, whenever it is handled.
fn key_at(agent: &mut AgentView, code: KeyCode, at: Instant) -> InputOutcome {
    agent.input_arrived = Some(at);
    let outcome = press(agent, code);
    agent.input_arrived = None;
    outcome
}

fn painted_since(agent: &AgentView) -> Instant {
    agent.painted_card.as_ref().expect("a frame was drawn").1
}

#[test]
fn first_paint_waits_for_the_rows_and_survives_an_unchanged_redraw() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    let painted = painted_since(&agent);
    assert!(painted >= agent.geometry_at.unwrap());
    draw(&mut agent, 70, 20);
    assert_eq!(painted_since(&agent), painted);
}

/// R-319 (1), Fable H1: an Enter that was read while a question was open, and handled after the permission card that
/// replaced it was painted, answers nothing; one read after the reaction time does.
#[test]
fn an_enter_read_before_the_card_was_painted_does_not_answer_it() {
    let mut agent = make_agent();
    questions(&mut agent, &["Which?"]);
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    agent.question_view = None;
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    let since = painted_since(&agent);
    let early = since.checked_sub(Duration::from_millis(50)).unwrap();
    assert_eq!(selected(&key_at(&mut agent, KeyCode::Enter, early)), None);
    let soon = since + Duration::from_millis(100);
    assert_eq!(selected(&key_at(&mut agent, KeyCode::Enter, soon)), None);
    let later = since + Duration::from_secs(2);
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Enter, later)),
        Some("once")
    );
}

/// R-319 (1): a key that came before the card was on the screen never answers it, however late it is handled.
#[test]
fn a_key_typed_before_the_card_was_painted_never_answers_it() {
    let mut agent = make_agent();
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    agent.permission_queue.push_back(card(1, &PLAIN));
    // The card exists but no frame has shown it, whatever time has passed
    let later = Instant::now() + Duration::from_secs(5);
    assert_eq!(selected(&key_at(&mut agent, KeyCode::Enter, later)), None);
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Char('2'), later)),
        None
    );
    draw(&mut agent, 70, 20);
    let since = painted_since(&agent);
    let typed = since.checked_sub(Duration::from_millis(1)).unwrap();
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Char('2'), typed)),
        None
    );
    let after = Instant::now() + Duration::from_secs(20);
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Char('2'), after)),
        Some("once")
    );
}

/// R-319 (1): Reject is never held: Ctrl+C, a reject digit and a double click on a painted reject row work the moment the
/// card is up, while the same inputs on an allow row are dropped.
#[test]
fn reject_always_works_inside_the_reaction_time() {
    use crossterm::event::{MouseButton, MouseEventKind};
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    let at = painted_since(&agent) + Duration::from_millis(10);
    agent.input_arrived = Some(at);
    assert!(matches!(
        key(&mut agent, KeyCode::Char('c'), KeyModifiers::CONTROL),
        InputOutcome::Action(Action::PermissionCancel)
    ));
    assert_eq!(selected(&press(&mut agent, KeyCode::Char('3'))), Some("no"));
    assert_eq!(selected(&press(&mut agent, KeyCode::Char('1'))), None);
    agent.permission_typed_at = None;
    let row_of = |agent: &AgentView, idx: usize| {
        let perm = agent.permission_queue.front().unwrap();
        let (_, _, y) = perm.painted_rows.iter().find(|r| r.0 == idx).unwrap();
        agent.pane_areas.prompt.y + y
    };
    for (idx, want) in [(0, None), (2, Some("no"))] {
        let row = row_of(&agent, idx);
        let mut click = || {
            agent.handle_input(
                &Event::Mouse(crossterm::event::MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: 10,
                    row,
                    modifiers: KeyModifiers::NONE,
                }),
                &ActionRegistry::defaults(),
            )
        };
        click();
        assert_eq!(selected(&click()), want, "row {idx}");
    }
}

/// R-319 (3), Grok H1: `e`, Backspace, `no` is the message `no`: nothing of it reaches an always-allow pattern.
#[test]
fn a_corrected_message_beginning_with_e_saves_no_pattern() {
    let mut agent = make_agent();
    let options = [
        ("allow-always-command", AllowAlways),
        ("once", AllowOnce),
        ("no", RejectOnce),
    ];
    agent.permission_queue.push_back(bash(card(1, &options)));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    press(&mut agent, KeyCode::Char('e'));
    press(&mut agent, KeyCode::Backspace);
    type_text(&mut agent, "no");
    assert!(agent.permission_pattern_edit.is_none());
    pause(&mut agent);
    draw(&mut agent, 70, 20);
    match press(&mut agent, KeyCode::Enter) {
        InputOutcome::Action(Action::PermissionFollowup(text)) => assert_eq!(text, "no"),
        other => panic!("{other:?}"),
    }
}

/// R-319 (1), minimal mode: its frames report through `note_painted_card` alone, and a card that none has reported is not
/// answered; once one has, an input read before it is still dropped (and counts as typing).
#[test]
fn minimal_mode_paint_receipts_gate_a_card_like_the_full_screen_ones() {
    let mut agent = make_agent();
    crate::minimal_api::note_painted_card(&mut agent);
    pause(&mut agent);
    agent.permission_queue.push_back(card(1, &PLAIN));
    let later = Instant::now() + Duration::from_secs(5);
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Char('2'), later)),
        None
    );
    assert!(agent.permission_typed_at.is_some(), "dropped as typing");
    crate::minimal_api::note_painted_card(&mut agent);
    let before = painted_since(&agent)
        .checked_sub(Duration::from_millis(1))
        .unwrap();
    agent.permission_typed_at = None;
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Char('2'), before)),
        None
    );
    assert!(agent.permission_typed_at.is_some(), "dropped as typing");
}

/// R-325 (a), Astra H1: Alt+2 read before the card was painted but handled after answers nothing, and a modifier never
/// grants however late it is read. Failed before: the digit handler ignores modifiers and the hold looked at plain text only.
#[test]
fn a_modified_digit_read_before_the_card_was_painted_answers_nothing() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    let since = painted_since(&agent);
    let alt_2 = |agent: &mut AgentView, at: Instant| {
        agent.input_arrived = Some(at);
        let outcome = key(agent, KeyCode::Char('2'), KeyModifiers::ALT);
        agent.input_arrived = None;
        selected(&outcome).map(str::to_owned)
    };
    let early = since.checked_sub(Duration::from_millis(5)).unwrap();
    assert_eq!(alt_2(&mut agent, early), None);
    assert_eq!(alt_2(&mut agent, since + Duration::from_secs(5)), None);
    let plain = since + Duration::from_secs(10);
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Char('2'), plain)),
        Some("once")
    );
}

/// R-325 (a), Fable H1: Enter answers card 1 and stays down; card 2 never takes the repeats, which arrive every 100 ms
/// for two seconds, and only a press after a pause answers it. Failed before: nothing marked the answer, so the first
/// repeat after the reaction time approved the next card unread.
#[test]
fn an_enter_held_across_two_cards_never_answers_the_second() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    agent.permission_queue.push_back(card(2, &PLAIN));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    let t0 = Instant::now();
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Enter, t0)),
        Some("always")
    );
    agent.permission_queue.pop_front();
    draw(&mut agent, 70, 20);
    for k in 1..=20 {
        let at = t0 + Duration::from_millis(100 * k);
        assert_eq!(
            selected(&key_at(&mut agent, KeyCode::Enter, at)),
            None,
            "repeat {k}"
        );
    }
    let pressed_again = t0 + Duration::from_millis(3500);
    assert_eq!(
        selected(&key_at(&mut agent, KeyCode::Enter, pressed_again)),
        Some("always")
    );
}

/// R-325 (a): a key repeat never answers, even long after the card is up. Failed before: only arrival time was looked at.
#[test]
fn a_key_repeat_never_answers_a_card() {
    use crossterm::event::KeyEventKind;
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    let repeat = Event::Key(KeyEvent::new_with_kind(
        KeyCode::Enter,
        KeyModifiers::NONE,
        KeyEventKind::Repeat,
    ));
    let outcome = agent.handle_input(&repeat, &ActionRegistry::defaults());
    assert_eq!(selected(&outcome), None);
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), Some("once"));
}

/// R-325 (c), Astra H3: `e`, Ctrl+U, paste `no`, then Enter saves no pattern: the edits inside the `e` window make it
/// feedback. Failed before: neither Ctrl+U nor a paste closed the editor, so Enter granted with the pattern `no`.
#[test]
fn e_then_ctrl_u_then_a_paste_is_feedback_and_saves_no_pattern() {
    let mut agent = make_agent();
    let options = [
        ("allow-always-command", AllowAlways),
        ("once", AllowOnce),
        ("no", RejectOnce),
    ];
    agent.permission_queue.push_back(bash(card(1, &options)));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    press(&mut agent, KeyCode::Char('e'));
    assert!(agent.permission_pattern_edit.is_some());
    key(&mut agent, KeyCode::Char('u'), KeyModifiers::CONTROL);
    agent.handle_input(&Event::Paste("no".into()), &ActionRegistry::defaults());
    assert!(agent.permission_pattern_edit.is_none());
    pause(&mut agent);
    draw(&mut agent, 70, 20);
    match press(&mut agent, KeyCode::Enter) {
        InputOutcome::Action(Action::PermissionFollowup(text)) => assert!(text.ends_with("no")),
        other => panic!("{other:?}"),
    }
}

/// R-325 (b), Fable M: a card that an overlay covered is not on the screen, so the frames drawn under it prove nothing;
/// once the overlay closes the card needs a new paint and the reaction time. Failed before: only modals and sub-agent
/// views counted as covering, the stamp of the old paint stayed, and Enter approved at once.
#[test]
fn a_card_an_overlay_covered_needs_a_new_paint_before_it_is_answered() {
    use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab};
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    agent.extensions_modal = Some(ExtensionsModalState::new(ExtensionsTab::McpServers));
    draw(&mut agent, 70, 20);
    assert!(agent.front_card().is_none());
    agent.extensions_modal = None;
    draw(&mut agent, 70, 20);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None);
    pause(&mut agent);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), Some("once"));
}

/// R-325: Reject is never held. Failed before: an early Enter on a selected reject row was dropped, and a reject digit
/// typed after text was swallowed by the typing guard.
#[test]
fn a_reject_is_never_held_by_paint_or_typing() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    press(&mut agent, KeyCode::Down);
    press(&mut agent, KeyCode::Down);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), Some("no"));

    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    press(&mut agent, KeyCode::Char('1'));
    assert!(agent.permission_typed_at.is_some(), "typing started");
    assert_eq!(selected(&press(&mut agent, KeyCode::Char('3'))), Some("no"));
}

#[test]
fn r329_block_viewer_covers_the_permission_card() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    agent.block_viewer = Some(crate::views::block_viewer::BlockViewerPane::for_plain_text(
        "title", "content",
    ));
    draw(&mut agent, 70, 20);
    assert!(agent.front_card().is_none());
    pause(&mut agent);
    agent.block_viewer = None;
    draw(&mut agent, 70, 20);
    assert_eq!(selected(&press(&mut agent, KeyCode::Enter)), None);
}

#[test]
fn r329_ctrl_o_requires_a_visible_permission_frame() {
    let mut agent = make_agent();
    agent.permission_queue.push_back(card(1, &PLAIN));
    let enables = |agent: &mut AgentView| {
        matches!(
            key(agent, KeyCode::Char('o'), KeyModifiers::CONTROL),
            InputOutcome::Action(Action::SetYoloMode(true))
        )
    };
    assert!(!enables(&mut agent));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    agent.active_subagent = Some("child".into());
    agent
        .subagent_views
        .insert("child".into(), Box::new(make_agent()));
    assert!(!enables(&mut agent));
    agent.active_subagent = None;
    pause(&mut agent);
    assert!(enables(&mut agent));
}

#[test]
fn r329_rejects_even_when_carried_or_offscreen() {
    let mut agent = make_agent();
    let options = [
        ("allow-always-command", AllowAlways),
        ("never", RejectAlways),
        ("no", RejectOnce),
    ];
    agent.permission_queue.push_back(bash(card(1, &options)));
    draw(&mut agent, 70, 20);
    pause(&mut agent);
    press(&mut agent, KeyCode::Char('e'));
    assert!(agent.permission_pattern_edit.is_some());
    key(&mut agent, KeyCode::Char('u'), KeyModifiers::CONTROL);
    agent.handle_input(&Event::Paste("no".into()), &ActionRegistry::defaults());
    assert!(matches!(press(&mut agent, KeyCode::Enter),
        InputOutcome::Action(Action::PermissionFollowup(text)) if text.ends_with("no")));
    agent.permission_queue[0].focus = PermissionFocus::Options;
    agent.permission_queue[0]
        .painted_rows
        .retain(|(i, _, _)| *i == 0);
    assert!(!agent.permission_queue[0].painted_rows.is_empty());
    assert_eq!(
        selected(&press(&mut agent, KeyCode::Char('2'))),
        Some("never")
    );
    assert_eq!(selected(&press(&mut agent, KeyCode::Char('3'))), Some("no"));
}

#[test]
fn r329_question_typing_stamps_the_arrival_time() {
    let mut agent = make_agent();
    questions(&mut agent, &["Which?"]);
    draw(&mut agent, 70, 20);
    let at = painted_since(&agent) + Duration::from_secs(2);
    key_at(&mut agent, KeyCode::Char('x'), at);
    assert_eq!(agent.typed_at, Some(at));
}

#[test]
fn r329_tab_and_esc_clear_typing_only_with_a_card_open() {
    for code in [KeyCode::Tab, KeyCode::Esc] {
        let mut agent = make_agent();
        let at = Instant::now();
        key_at(&mut agent, KeyCode::Char('x'), at);
        press(&mut agent, code);
        assert_eq!(agent.typed_at, Some(at));
        agent.permission_queue.push_back(card(1, &PLAIN));
        press(&mut agent, code);
        assert_eq!(agent.typed_at, None);
    }
}

/// Keys that edit a message (Tab, Left, Home, Ctrl+W, Alt+B) typed inside a burst are more of it: the Enter after them
/// is held. Up, Down and Ctrl+J/K move the cursor and end the burst, as the held notice says.
#[test]
fn editing_keys_inside_a_typing_burst_do_not_end_it() {
    const NO_REJECT: [(&str, acp::PermissionOptionKind); 2] =
        [("one", AllowOnce), ("two", AllowOnce)];
    let typed = || {
        let mut agent = make_agent();
        agent.permission_queue.push_back(card(1, &NO_REJECT));
        draw(&mut agent, 70, 20);
        settle(&mut agent);
        type_text(&mut agent, "ab");
        agent
    };
    for (code, modifiers) in [
        (KeyCode::Tab, KeyModifiers::NONE),
        (KeyCode::Left, KeyModifiers::NONE),
        (KeyCode::Home, KeyModifiers::NONE),
        (KeyCode::Char('w'), KeyModifiers::CONTROL),
        (KeyCode::Char('b'), KeyModifiers::ALT),
    ] {
        let mut agent = typed();
        key(&mut agent, code, modifiers);
        assert_eq!(
            selected(&press(&mut agent, KeyCode::Enter)),
            None,
            "{code:?} {modifiers:?}"
        );
        pause(&mut agent);
        assert!(
            selected(&press(&mut agent, KeyCode::Enter)).is_some(),
            "{code:?} {modifiers:?}: a deliberate Enter after a pause answers"
        );
    }
    for (code, modifiers, answer) in [
        (KeyCode::Down, KeyModifiers::NONE, "two"),
        (KeyCode::Char('j'), KeyModifiers::CONTROL, "two"),
        (KeyCode::Up, KeyModifiers::NONE, "one"),
    ] {
        let mut agent = typed();
        key(&mut agent, code, modifiers);
        assert_eq!(
            selected(&press(&mut agent, KeyCode::Enter)),
            Some(answer),
            "{code:?} {modifiers:?} ends the burst"
        );
    }
}
