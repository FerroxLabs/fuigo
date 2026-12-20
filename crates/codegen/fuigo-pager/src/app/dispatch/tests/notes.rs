//! Tests for feedback / remember / btw / recap dispatchers.

use super::*;
use crate::app::dispatch::{recap_unavailable_toast, scrollback_has_user_messages};
use crate::views::btw_overlay::{BtwOverlayState, BtwSavedAnswer, BtwSavedHistory};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

fn send_btw(app: &mut AppView, question: &str) -> uuid::Uuid {
    match dispatch(
        Action::SendBtw {
            question: question.into(),
            images: Vec::new(),
        },
        app,
    )
    .as_slice()
    {
        [
            Effect::SendBtw {
                request_id: Some(id),
                ..
            },
        ] => *id,
        other => panic!("expected one correlated /btw effect, got {other:?}"),
    }
}

fn btw_key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn esc() -> Event {
    btw_key(KeyCode::Esc)
}

fn answer_btw(app: &mut AppView, request_id: uuid::Uuid, answer: &str) {
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: AgentId(0),
            result: Ok(answer.into()),
            request_id: Some(request_id),
        }),
        app,
    );
}

#[test]
fn recap_unavailable_toast_empty_vs_with_messages() {
    assert_eq!(recap_unavailable_toast(false), "No messages yet");
    assert_eq!(recap_unavailable_toast(true), "Couldn't generate recap");
}

#[test]
fn manual_recap_with_no_messages_toasts_empty_state_and_skips_request() {
    let mut app = test_app_with_agent();
    app.session_recap_available = true;
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("/recap");
        assert!(!scrollback_has_user_messages(&agent.scrollback));
    }

    let effects = dispatch(Action::SendRecap { auto: false }, &mut app);

    assert!(
        effects.is_empty(),
        "empty session must not fire fuigo/recap: {effects:?}"
    );
    let agent = app.agents.get(&id).unwrap();
    assert!(agent.pending_recap_entry.is_none(), "no loading spinner");
    assert_eq!(
        agent.toast.as_ref().map(|(s, _)| s.as_str()),
        Some("No messages yet"),
        "empty session should say No messages yet, not Couldn't generate recap"
    );
    assert_eq!(agent.prompt.text(), "", "slash command text is cleared");
}

#[test]
fn manual_recap_with_messages_requests_and_shows_spinner() {
    let mut app = test_app_with_agent();
    app.session_recap_available = true;
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("hello"));
        assert!(scrollback_has_user_messages(&agent.scrollback));
    }

    let effects = dispatch(Action::SendRecap { auto: false }, &mut app);

    assert!(
        matches!(effects.as_slice(), [Effect::SendRecap { auto: false, .. }]),
        "expected SendRecap effect, got {effects:?}"
    );
    let agent = app.agents.get(&id).unwrap();
    assert!(
        agent.pending_recap_entry.is_some(),
        "manual recap shows a loading spinner when there is something to summarize"
    );
    assert!(agent.toast.is_none());
}

/// Regression: during session/load, scrollback is batched so `turn_count()` stays 0 until `end_batch`, but UserPrompt entries may already be present.
/// Manual `/recap` must still request a recap.
#[test]
fn manual_recap_during_batch_load_with_prompts_still_requests() {
    let mut app = test_app_with_agent();
    app.session_recap_available = true;
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.scrollback.begin_batch();
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("hello from resume"));
        // Batched push defers rebuild_turns: the turn index is stale, the entries aren't
        assert_eq!(agent.scrollback.turn_count(), 0);
        assert!(scrollback_has_user_messages(&agent.scrollback));
    }

    let effects = dispatch(Action::SendRecap { auto: false }, &mut app);

    assert!(
        matches!(effects.as_slice(), [Effect::SendRecap { auto: false, .. }]),
        "batched resume with user prompts must still fire fuigo/recap: {effects:?}"
    );
    let agent = app.agents.get(&id).unwrap();
    assert!(agent.pending_recap_entry.is_some());
    assert!(agent.toast.is_none());
    // Clean up batch for the test fixture (not required for the assertion).
    app.agents.get_mut(&id).unwrap().scrollback.end_batch();
}

/// While session replay is still streaming, don't claim "No messages yet" even if scrollback looks empty; history may arrive on the next notification.
#[test]
fn manual_recap_while_loading_replay_still_requests() {
    let mut app = test_app_with_agent();
    app.session_recap_available = true;
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.loading_replay = true;
        assert!(!scrollback_has_user_messages(&agent.scrollback));
    }

    let effects = dispatch(Action::SendRecap { auto: false }, &mut app);

    assert!(
        matches!(effects.as_slice(), [Effect::SendRecap { auto: false, .. }]),
        "loading_replay must not short-circuit to No messages yet: {effects:?}"
    );
    let agent = app.agents.get(&id).unwrap();
    assert!(agent.pending_recap_entry.is_some());
    assert!(agent.toast.is_none());
}

#[test]
fn recap_request_transport_failure_with_no_turns_uses_empty_toast() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let session_id = app.agents[&id].session.session_id.clone().unwrap();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        let spinner = agent
            .scrollback
            .push(crate::scrollback::entry::ScrollbackEntry::running(
                RenderBlock::session_event(SessionEvent::Recap {
                    summary: String::new(),
                    auto: false,
                }),
            ));
        agent.pending_recap_entry = Some(spinner);
        assert!(!scrollback_has_user_messages(&agent.scrollback));
    }

    dispatch(
        Action::TaskComplete(TaskResult::RecapRequested {
            session_id,
            auto: false,
            error: Some("transport down".into()),
        }),
        &mut app,
    );

    let agent = app.agents.get(&id).unwrap();
    assert!(agent.pending_recap_entry.is_none());
    assert_eq!(
        agent.toast.as_ref().map(|(s, _)| s.as_str()),
        Some("No messages yet")
    );
}

#[test]
fn recap_request_transport_failure_with_turns_uses_generic_toast() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let session_id = app.agents[&id].session.session_id.clone().unwrap();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent
            .scrollback
            .push_block(RenderBlock::user_prompt("hello"));
        let spinner = agent
            .scrollback
            .push(crate::scrollback::entry::ScrollbackEntry::running(
                RenderBlock::session_event(SessionEvent::Recap {
                    summary: String::new(),
                    auto: false,
                }),
            ));
        agent.pending_recap_entry = Some(spinner);
        assert!(scrollback_has_user_messages(&agent.scrollback));
    }

    dispatch(
        Action::TaskComplete(TaskResult::RecapRequested {
            session_id,
            auto: false,
            error: Some("transport down".into()),
        }),
        &mut app,
    );

    let agent = app.agents.get(&id).unwrap();
    assert!(agent.pending_recap_entry.is_none());
    assert_eq!(
        agent.toast.as_ref().map(|(s, _)| s.as_str()),
        Some("Couldn't generate recap")
    );
}

#[test]
fn fullscreen_btw_response_after_esc_does_not_reopen_the_panel() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let _ = dispatch(
        Action::SendPrompt("/btw side question".to_owned()),
        &mut app,
    );
    assert!(matches!(
        app.agents[&id].active_btw_state(),
        Some(crate::views::btw_overlay::BtwOverlayState::Loading { .. })
    ));
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;

    let request_id = app.agents[&id].btw_tabs[0]
        .request_id
        .expect("fullscreen /btw has an id");

    let _ = app.handle_input(&esc());
    assert!(app.agents[&id].active_btw_state().is_none());

    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: id,
            result: Ok("late".into()),
            request_id: Some(request_id),
        }),
        &mut app,
    );

    assert!(
        app.agents[&id].active_btw_state().is_none(),
        "a late answer must not reopen a cancelled /btw panel"
    );
}

/// Esc on a loading fullscreen `/btw` sends the shell-side cancel for exactly that request.
#[test]
fn fullscreen_btw_esc_while_loading_sends_the_shell_cancel() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let session_id = app.agents[&id].session.session_id.clone().expect("session");
    let effects = dispatch(
        Action::SendBtw {
            question: "side question".into(),
            images: Vec::new(),
        },
        &mut app,
    );
    let [
        Effect::SendBtw {
            request_id: Some(request_id),
            ..
        },
    ] = effects.as_slice()
    else {
        panic!("expected one correlated /btw send, got {effects:?}");
    };
    let request_id = *request_id;
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;
    app.pending_effects.clear();

    let _ = app.handle_input(&esc());

    assert!(
        matches!(
            app.pending_effects.as_slice(),
            [Effect::CancelBtw { session_id: sid, request_id: rid }] if *sid == session_id && *rid == request_id
        ),
        "Esc must queue the cancel, got {:?}",
        app.pending_effects
    );
}

/// Esc on an already-answered panel has nothing to cancel.
#[test]
fn fullscreen_btw_esc_after_answer_sends_no_cancel() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let _ = dispatch(
        Action::SendBtw {
            question: "side question".into(),
            images: Vec::new(),
        },
        &mut app,
    );
    let request_id = app.agents[&id].btw_tabs[0].request_id;
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: id,
            result: Ok("answer".into()),
            request_id,
        }),
        &mut app,
    );
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;

    let _ = app.handle_input(&esc());

    assert!(app.agents[&id].active_btw_state().is_none());
    assert!(app.pending_effects.is_empty());
}

#[test]
fn fullscreen_btw_second_question_leaves_both_in_flight() {
    let mut app = test_app_with_agent();
    let first = send_btw(&mut app, "first");
    let second = send_btw(&mut app, "second");

    let agent = &app.agents[&AgentId(0)];
    assert_ne!(first, second);
    assert_eq!(agent.btw_tabs.len(), 2);
    for (tab, id) in agent.btw_tabs.iter().zip([first, second]) {
        assert_eq!(tab.request_id, Some(id));
        assert!(matches!(tab.state, BtwOverlayState::Loading { .. }));
    }
    assert_eq!(agent.active_btw_tab, 1);
}

#[test]
fn fullscreen_btw_routes_each_answer_in_either_order() {
    for reverse in [false, true] {
        let mut app = test_app_with_agent();
        let first = send_btw(&mut app, "first");
        let second = send_btw(&mut app, "second");
        let mut replies = [(first, "one"), (second, "two")];
        if reverse {
            replies.reverse();
        }
        for (index, (request, answer)) in replies.into_iter().enumerate() {
            answer_btw(&mut app, request, answer);
            if index == 0 {
                let agent = &app.agents[&AgentId(0)];
                let outstanding = if reverse { first } else { second };
                assert!(agent.btw_tabs.iter().any(|tab| {
                    tab.request_id == Some(outstanding)
                        && matches!(tab.state, BtwOverlayState::Loading { .. })
                }));
            }
        }
        let agent = &app.agents[&AgentId(0)];
        assert_eq!(agent.btw_tabs.len(), 2);
        for (tab, (q, a)) in agent
            .btw_tabs
            .iter()
            .zip([("first", "one"), ("second", "two")])
        {
            assert!(
                matches!(&tab.state, BtwOverlayState::Done {question, content, ..}
                if question == q && content.text() == a)
            );
        }
        assert_eq!(agent.active_btw_tab, 1);
    }
}

#[test]
fn r376_btw_answers_leave_typing_and_suggestions_with_the_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = ActivePane::Prompt;
    let first = send_btw(&mut app, "first");
    let second = send_btw(&mut app, "second");
    answer_btw(&mut app, second, "second answer");
    let _ = app.handle_input(&btw_key(KeyCode::Char('x')));
    assert_eq!(
        app.agents[&id].prompt.text(),
        "x",
        "the reply must leave typing in the prompt"
    );
    assert_eq!(app.agents[&id].btw_tabs.len(), 2);

    let _ = app.handle_input(&btw_key(KeyCode::Backspace));
    let _ = app.handle_input(&btw_key(KeyCode::Left));
    assert_eq!(app.agents[&id].active_btw_tab, 1);
    crate::appearance::cache::set_prompt_suggestions(true);
    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .prompt
        .prompt_suggestion
        .set_suggestion_for_test("run the tests");
    agent.refresh_prompt_suggestion_gate();
    assert!(agent.prompt.prompt_suggestion_visible());
    let _ = app.handle_input(&btw_key(KeyCode::Right));
    assert_eq!(app.agents[&id].prompt.text(), "run the tests");

    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .prompt
        .prompt_suggestion
        .set_suggestion_for_test("run the tests again");
    let _ = app.handle_input(&btw_key(KeyCode::F(4)));
    let _ = app.handle_input(&btw_key(KeyCode::Right));
    assert_eq!(app.agents[&id].prompt.text(), "run the tests again");
    let _ = app.handle_input(&btw_key(KeyCode::F(4)));
    assert!(app.agents[&id].btw_tabs_focused());
    let _ = app.handle_input(&btw_key(KeyCode::Left));
    assert_eq!(app.agents[&id].active_btw_tab, 0);
    answer_btw(&mut app, first, "first answer");
    assert!(
        app.agents[&id].btw_tabs_focused(),
        "a reply preserves deliberate focus"
    );
    let _ = app.handle_input(&btw_key(KeyCode::Char('x')));
    assert_eq!(app.agents[&id].btw_tabs.len(), 1);
    assert_eq!(app.agents[&id].prompt.text(), "run the tests again");
}

#[test]
fn r376_btw_restored_text_is_scrubbed_before_display_and_folding() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let binding_epoch = app.agents[&id].session_binding_epoch;
    app.agents.get_mut(&id).unwrap().active_pane = ActivePane::Prompt;
    app.agents.get_mut(&id).unwrap().btw_history_pending = true;
    dispatch(
        Action::TaskComplete(TaskResult::BtwHistoryLoaded {
            agent_id: id,
            binding_epoch,
            result: Ok(BtwSavedHistory {
                truncated: None,
                answers: vec![BtwSavedAnswer {
                    question: "\x1b[31mquestion\x1b[0m\x07\u{202e}".into(),
                    answer: "\x1b[31mline one\x1b[0m\x07\u{2068}\nline two\u{2069}".into(),
                }],
            }),
        }),
        &mut app,
    );
    let Some(BtwOverlayState::Done {
        question, content, ..
    }) = app.agents[&id].active_btw_state()
    else {
        panic!("expected a restored answer");
    };
    assert_eq!(question.trim(), "question");
    assert_eq!(content.text(), "line one\nline two");

    let _ = app.handle_input(&esc());
    let agent = &app.agents[&id];
    let block = agent
        .scrollback
        .iter_entries()
        .find_map(|(_, entry)| match &entry.block {
            RenderBlock::Btw(block) => Some(block),
            _ => None,
        })
        .expect("dismissal folds the restored answer into scrollback");
    assert_eq!(block.question.trim(), "question");
    assert_eq!(block.content().text(), "line one\nline two");
}

#[test]
fn fullscreen_btw_hidden_answer_is_unread_until_arrow_navigation_shows_it() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = ActivePane::Prompt;
    let first = send_btw(&mut app, "first");
    let second = send_btw(&mut app, "second");

    answer_btw(&mut app, first, "first answer");
    let agent = &app.agents[&id];
    assert!(agent.btw_tabs[0].unread);
    assert_eq!(agent.active_btw_tab, 1);
    assert!(
        agent.active_pane != crate::app::agent_view::AgentPane::Btw,
        "a hidden reply leaves focus with the composer"
    );

    let _ = app.handle_input(&btw_key(KeyCode::F(4)));
    let _ = app.handle_input(&btw_key(KeyCode::Left));
    assert_eq!(app.agents[&id].active_btw_tab, 0);
    assert!(!app.agents[&id].btw_tabs[0].unread);
    answer_btw(&mut app, second, "second answer");
    assert!(app.agents[&id].btw_tabs[1].unread);
    let _ = app.handle_input(&btw_key(KeyCode::Right));
    assert_eq!(app.agents[&id].active_btw_tab, 1);
    assert!(!app.agents[&id].btw_tabs[1].unread);
}

#[test]
fn fullscreen_btw_resume_reopens_five_done_tabs_once_for_the_loaded_session() {
    let mut app = test_app();
    let id = AgentId(0);
    let session_id = acp::SessionId::new("btw-resume");
    dispatch(
        Action::LoadSession(session_id.to_string(), None, false),
        &mut app,
    );
    let effects = dispatch(
        Action::TaskComplete(TaskResult::SessionLoaded {
            restored_permission_mode: None,
            plan_review_restoring: false,
            attempt: 0,
            agent_id: id,
            session_id: session_id.clone(),
            models: None,
            code_restored: false,
            restore_summary: None,
            restore_degree: None,
            running_prompt_id: None,
            scheduler_background_loops: None,
        }),
        &mut app,
    );
    let binding_epoch = effects
        .iter()
        .find_map(|effect| match effect {
            Effect::FetchBtwHistory {
                agent_id,
                session_id: sid,
                binding_epoch,
            } if *agent_id == id && *sid == session_id => Some(*binding_epoch),
            _ => None,
        })
        .expect("resume must request the loaded session's side answers");
    let restored = || {
        Action::TaskComplete(TaskResult::BtwHistoryLoaded {
            agent_id: id,
            binding_epoch,
            result: Ok(BtwSavedHistory {
                truncated: Some(true),
                answers: (2..=6)
                    .rev()
                    .map(|i| BtwSavedAnswer {
                        question: format!("question {i}"),
                        answer: format!("answer {i}"),
                    })
                    .collect(),
            }),
        })
    };
    dispatch(restored(), &mut app);
    dispatch(restored(), &mut app);

    let agent = &app.agents[&id];
    assert!(agent.btw_history_truncated);
    assert_eq!(agent.btw_tabs.len(), 5);
    assert_eq!(agent.active_btw_tab, 4);
    for (tab, i) in agent.btw_tabs.iter().zip(2..=6) {
        assert!(
            matches!(&tab.state, BtwOverlayState::Done {question, content, ..}
            if *question == format!("question {i}") && content.text() == format!("answer {i}"))
        );
        assert!(!tab.unread);
    }
    let agent = app.agents.get_mut(&id).unwrap();
    agent.active_pane = crate::app::agent_view::AgentPane::Btw;
    agent.bind_session_id(acp::SessionId::new("replacement"));
    dispatch(restored(), &mut app);
    assert!(app.agents[&id].btw_tabs.is_empty());
    assert!(app.agents[&id].active_pane != crate::app::agent_view::AgentPane::Btw);
}

#[test]
fn minimal_btw_response_after_esc_is_ignored() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;
    let request_id = send_btw(&mut app, "side question");

    let _ = app.handle_input(&esc());
    assert!(app.agents[&id].btw_state.is_none());

    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: id,
            result: Ok("late".into()),
            request_id: Some(request_id),
        }),
        &mut app,
    );

    assert!(app.agents[&id].btw_state.is_none());
}

#[test]
fn minimal_done_dismisses_to_exactly_one_btw_block() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = ActivePane::Prompt;
    let request_id = send_btw(&mut app, "original question");
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: id,
            result: Ok("original answer".into()),
            request_id: Some(request_id),
        }),
        &mut app,
    );

    let _ = app.handle_input(&esc());

    let btw_blocks: Vec<_> = app.agents[&id]
        .scrollback
        .iter_entries()
        .filter_map(|(_, entry)| match &entry.block {
            RenderBlock::Btw(block) => Some(block),
            _ => None,
        })
        .collect();
    assert_eq!(btw_blocks.len(), 1);
    assert_eq!(btw_blocks[0].question, "original question");
    assert_eq!(btw_blocks[0].content().text(), "original answer");
}

#[test]
fn minimal_btw_requests_stay_independent_across_two_agents() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let first = AgentId(0);
    let second = AgentId(1);
    insert_placeholder_agent(&mut app, second);

    let first_old = send_btw(&mut app, "first old");
    let first_current = send_btw(&mut app, "first new");

    switch_to_agent(&mut app, second, SwitchCause::Picker);
    let second_request = send_btw(&mut app, "second");

    // Deliver the background first-agent responses while the second agent is active.
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: first,
            result: Ok("stale first answer".into()),
            request_id: Some(first_old),
        }),
        &mut app,
    );
    assert!(matches!(
        app.agents[&first].btw_state,
        Some(crate::views::btw_overlay::BtwOverlayState::Loading { ref question })
            if question == "first new"
    ));
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: first,
            result: Ok("current first answer".into()),
            request_id: Some(first_current),
        }),
        &mut app,
    );
    assert!(matches!(
        app.agents[&first].btw_state,
        Some(crate::views::btw_overlay::BtwOverlayState::Done { ref question, .. })
            if question == "first new"
    ));
    assert!(matches!(
        app.agents[&second].btw_state,
        Some(crate::views::btw_overlay::BtwOverlayState::Loading { ref question })
            if question == "second"
    ));

    // Dismiss the active second request, then its later response must be ignored.
    app.agents.get_mut(&second).unwrap().active_pane = ActivePane::Prompt;
    let _ = app.handle_input(&esc());
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: second,
            result: Ok("late second answer".into()),
            request_id: Some(second_request),
        }),
        &mut app,
    );
    assert!(app.agents[&second].btw_state.is_none());
    assert!(app.agents[&second].minimal_btw_lifecycle.is_none());
    assert!(matches!(
        app.agents[&first].btw_state,
        Some(crate::views::btw_overlay::BtwOverlayState::Done { ref question, .. })
            if question == "first new"
    ));

    // Reverse delivery order on fresh requests: active second completes first, then the background first response still resolves only the first panel
    switch_to_agent(&mut app, first, SwitchCause::Picker);
    let first_request = send_btw(&mut app, "first reverse");
    switch_to_agent(&mut app, second, SwitchCause::Picker);
    let second_request = send_btw(&mut app, "second reverse");
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: second,
            result: Ok("second reverse answer".into()),
            request_id: Some(second_request),
        }),
        &mut app,
    );
    dispatch(
        Action::TaskComplete(TaskResult::BtwResponse {
            agent_id: first,
            result: Ok("first reverse answer".into()),
            request_id: Some(first_request),
        }),
        &mut app,
    );
    assert!(matches!(
        app.agents[&second].btw_state,
        Some(crate::views::btw_overlay::BtwOverlayState::Done { ref question, .. })
            if question == "second reverse"
    ));
    assert!(matches!(
        app.agents[&first].btw_state,
        Some(crate::views::btw_overlay::BtwOverlayState::Done { ref question, .. })
            if question == "first reverse"
    ));
}

#[test]
fn fullscreen_btw_closing_one_tab_cancels_only_its_request_and_drops_its_late_reply() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().active_pane = ActivePane::Prompt;
    let keep = send_btw(&mut app, "keep");
    let close = send_btw(&mut app, "close");
    let _ = app.handle_input(&btw_key(KeyCode::F(4)));
    let _ = app.handle_input(&btw_key(KeyCode::Left));
    let _ = app.handle_input(&btw_key(KeyCode::Right));

    let _ = app.handle_input(&btw_key(KeyCode::Char('x')));
    assert!(matches!(
        app.pending_effects.as_slice(),
        [Effect::CancelBtw { request_id, .. }] if *request_id == close
    ));
    answer_btw(&mut app, close, "too late");
    let agent = &app.agents[&id];
    assert_eq!(agent.btw_tabs.len(), 1);
    assert_eq!(agent.btw_tabs[0].request_id, Some(keep));
    assert!(matches!(
        agent.active_btw_state(),
        Some(BtwOverlayState::Loading { .. })
    ));
    answer_btw(&mut app, keep, "still listening");
    assert!(matches!(app.agents[&id].active_btw_state(),
        Some(BtwOverlayState::Done {content, ..}) if content.text() == "still listening"));
}

#[test]
fn btw_no_session_feedback_is_mode_specific() {
    let id = AgentId(0);

    let mut minimal = test_app_with_agent();
    minimal.screen_mode = crate::app::ScreenMode::Minimal;
    minimal.agents.get_mut(&id).unwrap().session.session_id = None;
    assert!(
        dispatch(
            Action::SendBtw {
                question: "q".into(),
                images: Vec::new()
            },
            &mut minimal
        )
        .is_empty()
    );
    assert!(minimal.agents[&id].toast.is_none());
    assert!(last_system_text(&minimal, id).contains("No active session"));

    let mut fullscreen = test_app_with_agent();
    fullscreen.agents.get_mut(&id).unwrap().session.session_id = None;
    assert!(
        dispatch(
            Action::SendBtw {
                question: "q".into(),
                images: Vec::new()
            },
            &mut fullscreen
        )
        .is_empty()
    );
    assert_eq!(
        fullscreen.agents[&id]
            .toast
            .as_ref()
            .map(|(text, _)| text.as_str()),
        Some("No active session")
    );
    assert_eq!(fullscreen.agents[&id].scrollback.len(), 0);
}

/// Bare `/feedback` opens a freeform pane in the ask-user style, not a restyled prompt.
#[test]
fn enter_feedback_mode_opens_local_question_pane() {
    use crate::app::dispatch::FEEDBACK_QUESTION_LABEL;
    use crate::views::question_view::{LocalQuestionKind, QuestionFocus};

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
        agent.prompt.set_text("draft");
    }

    let effects = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    assert!(effects.is_empty(), "pane open is synchronous: {effects:?}");

    let agent = app.agents.get(&id).unwrap();
    let qv = agent
        .question_view
        .as_ref()
        .expect("bare /feedback must open a question pane");
    assert!(
        matches!(qv.local_kind, Some(LocalQuestionKind::Feedback)),
        "local kind should be Feedback, got {:?}",
        qv.local_kind
    );
    assert_eq!(qv.questions.len(), 1);
    assert!(
        qv.questions[0].options.is_empty(),
        "feedback pane is freeform-only"
    );
    assert_eq!(
        qv.questions[0].question, FEEDBACK_QUESTION_LABEL,
        "pane label is the whole question; guidance is the composer placeholder"
    );
    assert_eq!(
        qv.focus,
        QuestionFocus::InputMode,
        "should start ready to type freeform"
    );
    assert_eq!(
        agent.prompt_input_mode,
        crate::app::agent_view::PromptInputMode::Bash,
        "the mode rides with the draft: the stash carries no mode, so clearing it here would return the draft to a plain composer"
    );
}

/// Eligible sessions: Enter on the report advances to the trace-consent question instead of sending; turning trace upload on is preselected.
#[test]
fn feedback_enter_offers_trace_question_when_eligible() {
    use crate::app::app_view::InputOutcome;
    use crate::views::question_view::{FEEDBACK_TRACE_QUESTION_LABEL, QuestionSelection};

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .prompt
        .set_text("the tool crashed on empty input");

    let outcome = app
        .agents
        .get_mut(&AgentId(0))
        .unwrap()
        .submit_question_answers_for_test(false);
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Enter must advance to the trace question, not send yet: {outcome:?}"
    );
    let qv = app.agents[&AgentId(0)]
        .question_view
        .as_ref()
        .expect("trace question stays open");
    assert!(qv.is_feedback_trace());
    assert_eq!(qv.questions[0].question, FEEDBACK_TRACE_QUESTION_LABEL);
    assert_eq!(qv.questions[0].options.len(), 3);
    assert!(
        matches!(qv.selections[0], QuestionSelection::Single(Some(0))),
        "turning trace upload on is the default"
    );
}

/// Ineligible sessions skip the trace question: Enter sends immediately.
#[test]
fn feedback_enter_sends_directly_without_trace_offer() {
    use crate::app::app_view::InputOutcome;

    let mut app = app_with_feedback_pane("the tool crashed on empty input");
    match app
        .agents
        .get_mut(&AgentId(0))
        .unwrap()
        .submit_question_answers_for_test(false)
    {
        InputOutcome::Action(Action::SendFeedback {
            text, trace: None, ..
        }) => {
            assert_eq!(text, "the tool crashed on empty input")
        }
        other => panic!("expected immediate send, got {other:?}"),
    }
    assert!(
        app.agents[&AgentId(0)].question_view.is_none(),
        "pane closes on send"
    );
}

/// Enter on the preselected trace option turns trace upload on: this report's archive uploads and the consent persists.
#[test]
fn feedback_trace_enter_turns_on_trace_upload() {
    use crate::app::actions::FeedbackTraceChoice;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app_with_feedback_trace_question("clipboard is broken over ssh");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    let outcome =
        agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let InputOutcome::Action(action) = outcome else {
        panic!("Enter on the trace question must send: {outcome:?}");
    };
    match &action {
        Action::SendFeedback {
            text,
            images: _,
            trace: Some(FeedbackTraceChoice::AlwaysUpload),
        } => assert_eq!(text, "clipboard is broken over ssh"),
        other => panic!("expected the turn-on choice, got {other:?}"),
    }
    assert!(agent.question_view.is_none(), "card closes on send");

    let effects = dispatch(action, &mut app);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SendFeedback { .. })),
        "report must post: {effects:?}"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::UploadFeedbackTrace { .. })),
        "this report's archive must upload: {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistSetting {
                key: "trace_upload",
                ..
            }
        )),
        "the consent must persist: {effects:?}"
    );
}

/// "Yes, always upload" uploads now and persists `[telemetry] trace_upload`.
#[test]
fn feedback_trace_always_upload_persists_setting() {
    use crate::app::actions::FeedbackTraceChoice;

    let mut app = test_app_with_agent();
    let effects = dispatch(
        Action::SendFeedback {
            text: "clipboard is broken over ssh".into(),
            images: Default::default(),
            trace: Some(FeedbackTraceChoice::AlwaysUpload),
        },
        &mut app,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::UploadFeedbackTrace { .. })),
        "always includes this report's archive: {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistSetting {
                key: "trace_upload",
                value: crate::settings::SettingValue::Bool(true),
                ..
            }
        )),
        "always must persist the consent: {effects:?}"
    );
}

/// "Opt out and don't ask again" sends the report alone, latches the offer off for this session, and persists `[features] feedback_trace_card = false`.
#[test]
fn feedback_trace_never_ask_persists_suppression() {
    use crate::app::actions::FeedbackTraceChoice;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    let effects = dispatch(
        Action::SendFeedback {
            text: "clipboard is broken over ssh".into(),
            images: Default::default(),
            trace: Some(FeedbackTraceChoice::NeverAsk),
        },
        &mut app,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SendFeedback { .. })),
        "the report still sends: {effects:?}"
    );
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::UploadFeedbackTrace { .. })),
        "never-ask must not upload: {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistSetting {
                key: "feedback_trace_card",
                value: crate::settings::SettingValue::Bool(false),
                ..
            }
        )),
        "never-ask must persist the suppression: {effects:?}"
    );
    assert!(!app.feedback_trace_offer(), "offer latches off");
    assert!(
        app.feedback_trace_choice_latched,
        "sticky across auth-meta refreshes"
    );
}

/// Two Downs walk to "Opt out and don't ask again"; Enter maps to `NeverAsk`.
#[test]
fn feedback_trace_third_option_maps_to_never_ask() {
    use crate::app::actions::FeedbackTraceChoice;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app_with_feedback_trace_question("clipboard is broken over ssh");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let outcome =
        agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        matches!(
            outcome,
            InputOutcome::Action(Action::SendFeedback {
                trace: Some(FeedbackTraceChoice::NeverAsk),
                ..
            })
        ),
        "third option is don't-ask-again: {outcome:?}"
    );
}

/// One Down walks to "Opt out this time"; Enter sends the report alone.
#[test]
fn feedback_trace_no_upload_sends_report_alone() {
    use crate::app::actions::FeedbackTraceChoice;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app_with_feedback_trace_question("clipboard is broken over ssh");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let outcome =
        agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let InputOutcome::Action(action) = outcome else {
        panic!("Enter on the trace question must send: {outcome:?}");
    };
    assert!(
        matches!(
            &action,
            Action::SendFeedback {
                trace: Some(FeedbackTraceChoice::NoUpload),
                ..
            }
        ),
        "second option is no-upload: {action:?}"
    );

    let effects = dispatch(action, &mut app);
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::UploadFeedbackTrace { .. })),
        "no-upload must not archive: {effects:?}"
    );
}

/// Esc on the trace question skips the upload but still sends the report the user already committed with Enter.
#[test]
fn feedback_trace_esc_skips_upload_but_sends() {
    use crate::app::actions::FeedbackTraceChoice;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app_with_feedback_trace_question("clipboard is broken over ssh");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    let outcome =
        agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    match outcome {
        InputOutcome::Action(Action::SendFeedback {
            text,
            images: _,
            trace: Some(FeedbackTraceChoice::NoUpload),
        }) => assert_eq!(text, "clipboard is broken over ssh"),
        other => panic!("Esc must skip the trace, not the report: {other:?}"),
    }
    assert!(agent.question_view.is_none(), "card closes on skip-send");
}

#[test]
fn feedback_report_brackets_type_not_tabs() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE));
    assert!(
        agent.prompt.text().contains('['),
        "bracket must type: {:?}",
        agent.prompt.text()
    );
}

/// "Always upload" is a persistent consent: the same session must not offer the trace question again.
#[test]
fn feedback_always_upload_stops_reoffering_this_session() {
    use crate::app::actions::FeedbackTraceChoice;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    let _ = dispatch(
        Action::SendFeedback {
            text: "clipboard is broken over ssh".into(),
            images: Default::default(),
            trace: Some(FeedbackTraceChoice::AlwaysUpload),
        },
        &mut app,
    );
    assert!(
        !app.feedback_trace_offer(),
        "a persisted consent must clear the session-local offer"
    );

    // A later auth-meta refresh (login, subscription check) recomputes the offer from shell config
    // The persisted consent reaches that config asynchronously, so the refresh must not resurrect the question
    let meta = fuigo_shell::auth::AuthMeta {
        feedback_trace_offer: true,
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(
        !app.feedback_trace_offer(),
        "auth-meta refresh must not re-offer after 'always upload'"
    );

    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    assert!(
        !app.agents[&AgentId(0)]
            .question_view
            .as_ref()
            .expect("pane")
            .feedback_offer_trace,
        "the next /feedback must send directly"
    );
}

/// An individual coding-data opt-out does not suppress the offer: the card is exactly how opted-out users switch trace upload (and sharing) back on.
/// The turn-on option must advertise that it re-enables sharing.
#[test]
fn feedback_opted_out_still_gets_trace_offer() {
    use crate::app::app_view::InputOutcome;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.coding_data_retention_opt_out = true;
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    assert!(
        agent
            .question_view
            .as_ref()
            .expect("pane")
            .feedback_offer_trace,
        "opted-out users must still be asked (self-serve way back on)"
    );
    agent.prompt.set_text("clipboard is broken over ssh");
    let outcome = agent.submit_question_answers_for_test(false);
    assert!(matches!(outcome, InputOutcome::Changed), "{outcome:?}");
    let qv = agent.question_view.as_ref().expect("trace card");
    assert!(qv.is_feedback_trace());
    assert!(
        qv.questions[0].options[0]
            .description
            .contains("coding data sharing back on"),
        "the turn-on option must disclose the opt-in side effect: {:?}",
        qv.questions[0].options[0].description
    );
}

#[test]
fn feedback_team_admin_never_gets_trace_offer() {
    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.team_name = Some("acme".into());
    app.team_role = Some("Admin".into());
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    assert!(
        !app.agents[&AgentId(0)]
            .question_view
            .as_ref()
            .expect("pane")
            .feedback_offer_trace,
        "a team admin's /feedback must send directly, no consent card"
    );
}

/// Turning trace upload on while opted out is how a user switches sharing back on: it flips coding-data sharing through the standard write path.
/// This report's upload waits for that write to be confirmed (the storage proxy refuses uploads while the account is opted out).
#[test]
fn feedback_turn_on_while_opted_out_reenables_sharing_then_uploads() {
    use crate::app::actions::FeedbackTraceChoice;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.coding_data_retention_opt_out = true;
    let effects = dispatch(
        Action::SendFeedback {
            text: "clipboard is broken over ssh".into(),
            images: Default::default(),
            trace: Some(FeedbackTraceChoice::AlwaysUpload),
        },
        &mut app,
    );
    assert!(
        !app.coding_data_retention_opt_out,
        "turn-on must flip sharing back on (optimistic)"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SetCodingDataSharing { opted_in: true, .. })),
        "the server-side sharing write must be issued: {effects:?}"
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::UploadFeedbackTrace { .. })),
        "the upload must wait for the opt-in to land: {effects:?}"
    );
    assert!(
        !effects.iter().any(|e| matches!(
            e,
            Effect::PersistSetting {
                key: "trace_upload",
                ..
            }
        )),
        "the consent must not persist before the opt-in lands: {effects:?}"
    );
    let seq = app
        .feedback_trace_upload_pending
        .as_ref()
        .expect("upload parked on the sharing write")
        .seq;

    // The opt-in confirmation releases the parked upload and the deferred
    // consent persist.
    let effects = dispatch(
        Action::TaskComplete(TaskResult::CodingDataSharingUpdated {
            agent_id: AgentId(0),
            opted_in: true,
            seq,
        }),
        &mut app,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::UploadFeedbackTrace { .. })),
        "confirmed opt-in must release the parked upload: {effects:?}"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::PersistSetting {
                key: "trace_upload",
                value: crate::settings::SettingValue::Bool(true),
                ..
            }
        )),
        "confirmed opt-in must persist the consent: {effects:?}"
    );
    assert!(
        app.feedback_trace_upload_pending.is_none(),
        "the parked upload is consumed"
    );
}

/// A write that confirms with `opted_in = false` (the server kept sharing off) must behave like the failure path.
/// No upload, no persist, and the latch is undone so the card can re-offer.
#[test]
fn feedback_turn_on_unlatches_when_the_confirm_keeps_sharing_off() {
    use crate::app::actions::FeedbackTraceChoice;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.coding_data_retention_opt_out = true;
    let _ = dispatch(
        Action::SendFeedback {
            text: "clipboard is broken over ssh".into(),
            images: Default::default(),
            trace: Some(FeedbackTraceChoice::AlwaysUpload),
        },
        &mut app,
    );
    let seq = app
        .feedback_trace_upload_pending
        .as_ref()
        .expect("upload parked on the sharing write")
        .seq;

    let effects = dispatch(
        Action::TaskComplete(TaskResult::CodingDataSharingUpdated {
            agent_id: AgentId(0),
            opted_in: false,
            seq,
        }),
        &mut app,
    );
    assert!(
        !effects.iter().any(|e| matches!(
            e,
            Effect::UploadFeedbackTrace { .. } | Effect::PersistSetting { .. }
        )),
        "a confirm that keeps sharing off must not upload or persist: {effects:?}"
    );
    assert!(
        app.feedback_trace_upload_pending.is_none(),
        "the parked upload is consumed"
    );
    assert!(
        app.feedback_trace_offer() && !app.feedback_trace_choice_latched,
        "the card must be able to re-offer"
    );
}

/// A failed opt-in write drops the parked upload: the storage proxy would still refuse it, and the user already sees the failure toast.
/// The report itself was sent before the upload was parked.
#[test]
fn feedback_turn_on_upload_is_dropped_when_the_opt_in_write_fails() {
    use crate::app::actions::FeedbackTraceChoice;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.coding_data_retention_opt_out = true;
    let send_effects = dispatch(
        Action::SendFeedback {
            text: "clipboard is broken over ssh".into(),
            images: Default::default(),
            trace: Some(FeedbackTraceChoice::AlwaysUpload),
        },
        &mut app,
    );
    let seq = app
        .feedback_trace_upload_pending
        .as_ref()
        .expect("upload parked on the sharing write")
        .seq;

    let effects = dispatch(
        Action::TaskComplete(TaskResult::CodingDataSharingFailed {
            agent_id: AgentId(0),
            error: "boom".into(),
            rollback_to_opted_in: false,
            seq,
        }),
        &mut app,
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::UploadFeedbackTrace { .. })),
        "a failed opt-in must not upload: {effects:?}"
    );
    assert!(
        app.feedback_trace_upload_pending.is_none(),
        "the parked upload is dropped, not leaked"
    );
    assert!(
        app.coding_data_retention_opt_out,
        "the optimistic flip is rolled back"
    );
    // Neither dispatch persisted the consent: it was deferred to the confirm, which never came
    assert!(
        !send_effects.iter().chain(effects.iter()).any(|e| matches!(
            e,
            Effect::PersistSetting {
                key: "trace_upload",
                ..
            }
        )),
        "a failed opt-in must never persist trace_upload: {send_effects:?} {effects:?}"
    );
    assert!(
        app.feedback_trace_offer() && !app.feedback_trace_choice_latched,
        "the card must be able to re-offer after a failed opt-in"
    );
}

/// An ACP question displacing the trace-consent card must not drop the report the user already committed with Enter.
/// It sends without a trace, like Esc/skip.
#[test]
fn acp_question_displacing_trace_card_still_sends_report() {
    let mut app = app_with_feedback_trace_question("clipboard is broken over ssh");
    let (args, _rx) = make_ask_user_question_args("acp-driven-question");
    assert!(crate::app::acp_handler::handle_ask_user_question(
        args, &mut app
    ));

    assert!(
        app.pending_effects.iter().any(|e| matches!(
            e,
            Effect::SendFeedback { feedback_text, .. }
                if feedback_text == "clipboard is broken over ssh"
        )),
        "displaced trace card must still post the report: {:?}",
        app.pending_effects
    );
    let agent = &app.agents[&AgentId(0)];
    assert_eq!(
        agent
            .question_view
            .as_ref()
            .expect("ACP question is now active")
            .tool_call_id,
        "acp-driven-question"
    );
    assert!(
        last_system_text(&app, AgentId(0)).contains("sent without a trace"),
        "the user must learn what happened to the report"
    );
}

/// Esc (and any other `dismiss_question_view` caller) on the trace-consent card must send the committed report without a trace, like skip.
/// It must never drop the report silently.
#[test]
fn dismissing_the_trace_card_still_sends_the_report() {
    use crate::app::actions::FeedbackTraceChoice;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app_with_feedback_trace_question("clipboard is broken over ssh");
    let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    let outcome = app
        .agents
        .get_mut(&AgentId(0))
        .unwrap()
        .handle_question_key_for_test(&esc);
    assert!(
        matches!(
            outcome,
            InputOutcome::Action(Action::SendFeedback {
                ref text,
                trace: Some(FeedbackTraceChoice::NoUpload),
                ..
            }) if text == "clipboard is broken over ssh"
        ),
        "dismissal must post the committed report without a trace: {outcome:?}"
    );
}

/// A fresh install initializes before login, so the connection-time snapshot of the trace offer is `false`.
/// The authenticate meta must refresh it or the first post-login `/feedback` silently skips the consent question.
#[test]
fn auth_meta_refreshes_feedback_trace_offer() {
    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = false; // initialize ran logged-out

    let meta = fuigo_shell::auth::AuthMeta {
        feedback_trace_offer: true,
        coding_data_retention_opt_out: false,
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(app.feedback_trace_offer(), "login must refresh the offer");

    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    assert!(
        app.agents[&AgentId(0)]
            .question_view
            .as_ref()
            .expect("pane")
            .feedback_offer_trace,
        "post-login /feedback must offer the trace question"
    );
}

/// Builds the trace-consent stage the way the UI reaches it: open, type, Enter.
fn app_with_feedback_trace_question(report: &str) -> crate::app::app_view::AppView {
    use crate::app::app_view::InputOutcome;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.prompt.set_text(report);
    let outcome = agent.submit_question_answers_for_test(false);
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Enter should open the trace question: {outcome:?}"
    );
    assert!(
        agent
            .question_view
            .as_ref()
            .is_some_and(|qv| qv.is_feedback_trace()),
        "trace question must be up"
    );
    app
}

/// Full-TUI `/feedback {text}` opens the same pane with the text already in the box.
#[test]
fn open_feedback_pane_prefills_inline_text() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("unrelated draft");
    }

    let effects = dispatch(
        Action::OpenFeedbackPane {
            prefill: Some("the tool crashed on empty input".into()),
            images: Default::default(),
        },
        &mut app,
    );
    assert!(
        effects.is_empty(),
        "opening the pane needs no effects: {effects:?}"
    );

    let agent = app.agents.get(&id).unwrap();
    let qv = agent
        .question_view
        .as_ref()
        .expect("prefilled /feedback must open a question pane");
    assert_eq!(
        qv.feedback_report(),
        "the tool crashed on empty input",
        "prefill must land in the report box"
    );
    assert_eq!(
        agent.prompt.text(),
        "the tool crashed on empty input",
        "composer shows the prefill while the card has input focus"
    );
}

/// No session: bare `/feedback` shows a notice instead of opening the pane.
#[test]
fn enter_feedback_mode_requires_session() {
    let id = AgentId(0);

    let mut fullscreen = test_app_with_agent();
    fullscreen.agents.get_mut(&id).unwrap().session.session_id = None;
    assert!(
        dispatch(
            Action::OpenFeedbackPane {
                prefill: None,
                images: Default::default()
            },
            &mut fullscreen
        )
        .is_empty()
    );
    let agent = fullscreen.agents.get(&id).unwrap();
    assert!(agent.question_view.is_none());
    assert_eq!(
        agent.toast.as_ref().map(|(t, _)| t.as_str()),
        Some("No active session")
    );
    assert_eq!(agent.scrollback.len(), 0);

    // Minimal mode: toast is invisible, so use a system block instead.
    let mut minimal = test_app_with_agent();
    minimal.screen_mode = crate::app::ScreenMode::Minimal;
    minimal.agents.get_mut(&id).unwrap().session.session_id = None;
    assert!(
        dispatch(
            Action::OpenFeedbackPane {
                prefill: None,
                images: Default::default()
            },
            &mut minimal
        )
        .is_empty()
    );
    let agent = minimal.agents.get(&id).unwrap();
    assert!(agent.question_view.is_none());
    assert!(agent.toast.is_none(), "minimal must not rely on toast");
    assert!(
        last_system_text(&minimal, id).contains("No active session"),
        "minimal must show a system notice"
    );
}

/// Busy question slot: minimal mode uses a system notice, not a toast.
#[test]
fn enter_feedback_mode_busy_question_is_mode_specific() {
    use crate::views::prompt_widget::StashedPrompt;
    use crate::views::question_view::{LocalQuestionKind, QuestionViewState};
    use fuigo_tools::implementations::fuigo_build::ask_user_question::Question;

    let id = AgentId(0);
    let occupy = |agent: &mut crate::app::agent_view::AgentView| {
        let q = Question {
            question: "busy?".into(),
            options: vec![],
            multi_select: Some(false),
            id: None,
        };
        agent.question_view = Some(
            QuestionViewState::new("busy".into(), vec![q], StashedPrompt::default())
                .with_local_kind(LocalQuestionKind::Feedback),
        );
    };

    let mut fullscreen = test_app_with_agent();
    occupy(fullscreen.agents.get_mut(&id).unwrap());
    assert!(
        dispatch(
            Action::OpenFeedbackPane {
                prefill: None,
                images: Default::default()
            },
            &mut fullscreen
        )
        .is_empty()
    );
    assert_eq!(
        fullscreen.agents[&id]
            .toast
            .as_ref()
            .map(|(t, _)| t.as_str()),
        Some("Finish answering the current question first")
    );

    let mut minimal = test_app_with_agent();
    minimal.screen_mode = crate::app::ScreenMode::Minimal;
    occupy(minimal.agents.get_mut(&id).unwrap());
    assert!(
        dispatch(
            Action::OpenFeedbackPane {
                prefill: None,
                images: Default::default()
            },
            &mut minimal
        )
        .is_empty()
    );
    assert!(minimal.agents[&id].toast.is_none());
    assert!(last_system_text(&minimal, id).contains("Finish answering the current question first"));
}

/// Casual commenting parks its draft and keeps the composer live, the opposite of a permission.
/// Closing a card over it therefore restores into the composer and leaves the parked draft alone.
#[test]
fn casual_commenting_keeps_its_parked_draft_when_a_card_closes() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let id = AgentId(0);
    let mut app = test_app_with_agent();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.prompt.set_text("pre-comment draft");
        agent.casual_stashed_prompt = Some(agent.prompt.stash());
        agent.prompt.set_text("the casual comment");
    }

    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    let agent = app.agents.get_mut(&id).unwrap();
    assert!(
        agent.question_view.is_some(),
        "a parked casual comment does not block the pane"
    );
    agent.prompt.set_text("a report");
    agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    assert_eq!(
        agent.prompt.text(),
        "the casual comment",
        "the live comment comes back to the composer"
    );
    assert_eq!(
        agent
            .casual_stashed_prompt
            .as_ref()
            .map(|s| s.text.as_str()),
        Some("pre-comment draft"),
        "the parked pre-comment draft must survive"
    );
}

/// A line viewer outranks every card for keys, so opening the pane under one would leave a box the user cannot type into.
#[test]
fn enter_feedback_mode_refuses_under_a_line_viewer() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    // A directory of this test's own: under a fixed name in the shared temp dir, another suite on the host finishing this same test deleted the file before the viewer opened it ("the preview is open", P78).
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("feedback_guard_line_viewer.txt");
    std::fs::write(&path, "a preview line\n").unwrap();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.open_line_viewer(&path, None);
        assert!(agent.line_viewer.is_some(), "the preview is open");
    }

    assert!(
        dispatch(
            Action::OpenFeedbackPane {
                prefill: None,
                images: Default::default()
            },
            &mut app
        )
        .is_empty()
    );

    assert!(
        app.agents[&id].question_view.is_none(),
        "the pane must not open under a viewer that owns the keyboard"
    );
}

/// A plan approval owns the composer and outranks the pane for keys, so the pane must refuse rather than open unreachable.
#[test]
fn enter_feedback_mode_refuses_under_a_plan_approval() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("draft the plan stashed");
        agent.plan_approval_view =
            Some(crate::app::agent_view::test_fixtures::make_plan_approval_view_state());
    }

    assert!(
        dispatch(
            Action::OpenFeedbackPane {
                prefill: None,
                images: Default::default()
            },
            &mut app
        )
        .is_empty()
    );

    let agent = &app.agents[&id];
    assert!(
        agent.question_view.is_none(),
        "the pane must not open under a plan approval"
    );
    assert_eq!(
        agent.toast.as_ref().map(|(t, _)| t.as_str()),
        Some("Close or answer what's open before sending feedback")
    );
    assert_eq!(
        agent.prompt.text(),
        "draft the plan stashed",
        "refusing must not stash or blank the composer"
    );
}

/// A failed send reports the error and leaves the composer alone.
/// The shell persisted the report locally before the POST, so nothing is lost here.
#[test]
fn feedback_failed_reports_the_error_and_spares_the_composer() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("unrelated draft");

    let _ = dispatch(
        Action::TaskComplete(crate::app::actions::TaskResult::FeedbackFailed {
            agent_id: id,
            error: "disabled".into(),
        }),
        &mut app,
    );

    assert!(last_system_text(&app, id).contains("Couldn't send feedback"));
    assert_eq!(
        app.agents[&id].prompt.text(),
        "unrelated draft",
        "a failed report must not land in the composer, which sends to the model"
    );
}

/// Every System block text in the agent's scrollback, oldest first.
fn p152_system_texts(app: &AppView, id: AgentId) -> Vec<String> {
    let sb = &app.agents[&id].scrollback;
    (0..sb.len())
        .filter_map(|i| match &sb.get(i)?.block {
            RenderBlock::System(sys) => Some(sys.text.clone()),
            _ => None,
        })
        .collect()
}

/// P152 (e2e lane B #3): `/feedback` thanks the user only once the report actually went out. Sending it is not success:
/// with feedback disabled (or the POST failing) the user saw "Thanks for the feedback!" and then "Couldn't send
/// feedback", which contradict each other. A failed send shows one message, the reason, and no thanks.
#[test]
fn p152_feedback_failure_shows_one_message_and_no_thanks() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    let effects = dispatch(
        Action::SendFeedback {
            text: "the tool crashed".into(),
            images: Default::default(),
            trace: None,
        },
        &mut app,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SendFeedback { .. })),
        "the report is sent: {effects:?}"
    );
    let _ = dispatch(
        Action::TaskComplete(crate::app::actions::TaskResult::FeedbackFailed {
            agent_id: id,
            error: "Feedback is disabled. To enable, set FUIGO_FEEDBACK_ENABLED=true or [features] feedback = true in config.toml.".into(),
        }),
        &mut app,
    );
    let texts = p152_system_texts(&app, id);
    assert!(
        texts.iter().all(|t| !t.contains("Thanks")),
        "a report that was not sent must not be thanked for: {texts:?}"
    );
    let failures: Vec<_> = texts.iter().filter(|t| t.contains("feedback")).collect();
    assert_eq!(
        failures.len(),
        1,
        "exactly one message about the failed send: {texts:?}"
    );
    assert!(
        failures[0].contains("Feedback is disabled"),
        "the message says why: {texts:?}"
    );
}

/// P152: the thanks arrives with the confirmation that the report was sent, exactly once.
#[test]
fn p152_feedback_thanks_follow_the_confirmed_send() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    let _ = dispatch(
        Action::SendFeedback {
            text: "the tool crashed".into(),
            images: Default::default(),
            trace: None,
        },
        &mut app,
    );
    assert!(
        p152_system_texts(&app, id)
            .iter()
            .all(|t| !t.contains("Thanks")),
        "no thanks before the send is confirmed"
    );
    let _ = dispatch(
        Action::TaskComplete(crate::app::actions::TaskResult::FeedbackComplete { agent_id: id }),
        &mut app,
    );
    let thanks = p152_system_texts(&app, id)
        .into_iter()
        .filter(|t| t.contains("Thanks for the feedback"))
        .count();
    assert_eq!(thanks, 1, "one thanks once the send is confirmed");
}

/// P152 (Astra r2 #6): when the tab the report came from closed before the send finished, the outcome is still shown,
/// as a toast on the tab the user is on.
#[test]
fn p152_feedback_outcome_survives_a_closed_tab() {
    let mut app = test_app_with_agent();
    let gone = AgentId(99);
    assert!(!app.agents.contains_key(&gone));
    let _ = dispatch(
        Action::TaskComplete(crate::app::actions::TaskResult::FeedbackComplete { agent_id: gone }),
        &mut app,
    );
    let texts = p152_system_texts(&app, AgentId(0));
    assert!(
        texts.iter().any(|t| t.contains("Thanks for the feedback")),
        "the thanks reaches the open tab's scrollback: {texts:?}"
    );
    let _ = dispatch(
        Action::TaskComplete(crate::app::actions::TaskResult::FeedbackFailed {
            agent_id: gone,
            error: "Feedback is disabled".into(),
        }),
        &mut app,
    );
    let texts = p152_system_texts(&app, AgentId(0));
    assert!(
        texts.iter().any(|t| t.contains("Couldn't send feedback")),
        "the failure reaches the open tab's scrollback: {texts:?}"
    );
}

/// Inline `/feedback <text>` with no session has nowhere to send, so it says so instead of failing silently.
#[test]
fn send_feedback_without_a_session_says_so() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    app.agents.get_mut(&id).unwrap().session.session_id = None;

    assert!(
        dispatch(
            Action::SendFeedback {
                text: "long report".into(),
                images: Default::default(),
                trace: Some(crate::app::actions::FeedbackTraceChoice::NoUpload),
            },
            &mut app
        )
        .is_empty()
    );

    assert!(last_system_text(&app, id).contains("No active session"));
}

fn app_with_feedback_pane(report: &str) -> crate::app::app_view::AppView {
    let mut app = test_app_with_agent();
    // Typing a slash command means the keyboard is on the prompt, and a card parked in the scrollback owns no keys.
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let effects = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    assert!(effects.is_empty(), "pane open is synchronous: {effects:?}");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.prompt.set_text(report);
    app
}

/// Enter on the feedback pane sends the report through the production submit path and closes the pane.
/// Empty Enter holds the pane open instead.
#[test]
fn feedback_pane_enter_sends_report() {
    use crate::app::app_view::InputOutcome;

    let mut app = app_with_feedback_pane("  the tool crashed on empty input  ");
    let outcome = app
        .agents
        .get_mut(&AgentId(0))
        .unwrap()
        .submit_question_answers_for_test(false);
    match outcome {
        InputOutcome::Action(Action::SendFeedback {
            text,
            images,
            trace: None,
        }) => {
            assert_eq!(text, "the tool crashed on empty input");
            assert!(images.is_empty(), "no images were pasted into the pane");
        }
        other => panic!("expected SendFeedback action, got {other:?}"),
    }
    let agent = &app.agents[&AgentId(0)];
    assert!(agent.question_view.is_none(), "pane must close on send");
    assert_eq!(agent.prompt.text(), "", "composer returns to the stash");

    let mut empty = app_with_feedback_pane("   ");
    let outcome = empty
        .agents
        .get_mut(&AgentId(0))
        .unwrap()
        .submit_question_answers_for_test(false);
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        empty.agents[&AgentId(0)].question_view.is_some(),
        "blank Enter must keep the pane open"
    );
}

/// Screenshot-only feedback must submit, not hit the hold-open path for an empty report.
#[test]
fn feedback_pane_enter_sends_image_only_report() {
    use crate::app::app_view::InputOutcome;

    let mut app = app_with_feedback_pane("");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent
        .prompt
        .insert_image(test_pasted_png())
        .expect("chip inserts");
    assert!(agent.prompt.text().contains("[Image #1]"));

    let outcome = agent.submit_question_answers_for_test(false);
    match outcome {
        InputOutcome::Action(Action::SendFeedback {
            text,
            images,
            trace: None,
        }) => {
            assert_eq!(text, "[Image #1]");
            assert_eq!(images.len(), 1, "the pasted image travels with the report");
        }
        other => panic!("expected SendFeedback action, got {other:?}"),
    }
    assert!(
        app.agents[&AgentId(0)].question_view.is_none(),
        "pane must close on an image-only send"
    );
}

/// Enter immediately after a paste must not drop the screenshot.
#[test]
fn feedback_pane_enter_during_paste_probe_defers_then_reissues_with_image() {
    use crate::app::agent_view::AgentDeferredSend;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app_with_feedback_pane("screenshot incoming");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.paste_probe_in_flight = 1;

    let outcome =
        agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
        outcome,
        crate::app::app_view::InputOutcome::Changed
    ));
    assert!(agent.question_view.is_some(), "pane holds for the probe");
    assert_eq!(agent.deferred_send, Some(AgentDeferredSend::SubmitFeedback));

    agent.paste_probe_in_flight = 0;
    agent
        .prompt
        .insert_image(test_pasted_png())
        .expect("chip inserts");
    let kind = agent
        .take_deferred_send_after_paste()
        .expect("stash drains once probes settle");
    match agent.resume_deferred_send(kind) {
        Some(Action::SendFeedback {
            text,
            images,
            trace: None,
        }) => {
            assert!(text.contains("screenshot incoming"));
            assert!(text.contains("[Image #1]"));
            assert_eq!(images.len(), 1, "the probed image travels with it");
        }
        other => panic!("expected SendFeedback reissue, got {other:?}"),
    }
    assert!(agent.question_view.is_none(), "reissue closes the pane");

    // Dismissing the pane during the probe window clears the stash so it cannot fire on a later pane; a manually built reissue is also a no-op
    let mut gone = app_with_feedback_pane("dismissed");
    let agent = gone.agents.get_mut(&AgentId(0)).unwrap();
    agent.deferred_send = Some(AgentDeferredSend::SubmitFeedback);
    agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(agent.question_view.is_none(), "Esc dismisses the pane");
    assert_eq!(agent.deferred_send, None, "dismissal drops the stash");
    assert!(
        agent
            .resume_deferred_send(AgentDeferredSend::SubmitFeedback)
            .is_none()
    );
}

fn test_pasted_png() -> crate::prompt_images::PastedImage {
    crate::prompt_images::from_clipboard_data(&crate::clipboard::ImageData {
        data: vec![
            0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0, 0, 0, 0, 0,
        ],
        mime_type: "image/png".to_string(),
    })
}

/// `/btw` composed alongside a pasted image: the chip is drained into the action and travels as
/// `fuigo/btw` content blocks (text + image), so the side question can see the picture.
#[test]
fn inline_btw_carries_composer_images_as_content_blocks() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.prompt.set_text("/btw what is this ");
        let end = agent.prompt.text().len();
        agent.prompt.set_cursor(end);
        agent.prompt.insert_image(test_pasted_png()).expect("chip");
    }
    let composed = app.agents[&id].prompt.text().to_string();
    assert!(composed.contains("[Image #1]"));

    let effects = dispatch(Action::SendPrompt(composed), &mut app);
    let [
        Effect::SendBtw {
            blocks, question, ..
        },
    ] = effects.as_slice()
    else {
        panic!("expected a single SendBtw effect, got {effects:?}");
    };
    assert!(question.contains("what is this"));
    let blocks = blocks
        .as_ref()
        .expect("an image-bearing /btw sends content blocks");
    assert!(
        blocks
            .iter()
            .any(|block| matches!(block, agent_client_protocol::ContentBlock::Image(_))),
        "the composer image must ride along as an image block: {blocks:?}"
    );
    assert!(
        matches!(blocks.first(), Some(agent_client_protocol::ContentBlock::Text(t)) if t.text.contains("what is this")),
        "the text block carries the question: {blocks:?}"
    );
    assert!(
        app.agents[&id].prompt.images.is_empty(),
        "the composer chips are consumed by the side question"
    );
}

/// A text-only `/btw` keeps the legacy text-only wire (no `content`).
#[test]
fn text_only_btw_sends_no_content_blocks() {
    let mut app = test_app_with_agent();
    let effects = dispatch(
        Action::SendBtw {
            question: "plain".into(),
            images: Vec::new(),
        },
        &mut app,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::SendBtw { blocks: None, .. }]
    ));
}

/// Full TUI inline `/feedback <text>` composed alongside a pasted image.
/// The chip survives the composer wipe, shows up live in the prefilled pane, and travels with the submitted report.
#[test]
fn inline_feedback_carries_composer_images_into_the_pane() {
    use crate::app::app_view::InputOutcome;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.active_pane = crate::app::agent_view::AgentPane::Prompt;
        agent.prompt.set_text("/feedback broken thing ");
        let end = agent.prompt.text().len();
        agent.prompt.set_cursor(end);
        agent.prompt.insert_image(test_pasted_png()).expect("chip");
    }
    let composed = app.agents[&id].prompt.text().to_string();
    assert!(composed.contains("[Image #1]"));

    let _ = dispatch(Action::SendPrompt(composed), &mut app);

    let agent = app.agents.get_mut(&id).unwrap();
    assert!(
        agent
            .question_view
            .as_ref()
            .is_some_and(|qv| qv.is_feedback_report()),
        "inline /feedback must open the prefilled pane"
    );
    assert_eq!(
        agent.prompt.images.len(),
        1,
        "the composer image must be adopted as a live chip"
    );
    assert!(agent.prompt.text().contains("[Image #1]"));

    match agent.submit_question_answers_for_test(false) {
        InputOutcome::Action(Action::SendFeedback {
            text,
            images,
            trace: None,
        }) => {
            assert_eq!(text, "broken thing [Image #1]");
            assert_eq!(images.len(), 1, "the adopted image travels on submit");
        }
        other => panic!("expected SendFeedback action, got {other:?}"),
    }
}

/// Minimal-mode inline `/feedback <text>` submits immediately.
/// A composer image must travel with the submission instead of dying with the composer wipe.
#[test]
fn minimal_inline_feedback_sends_composer_images() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("/feedback broken thing ");
        let end = agent.prompt.text().len();
        agent.prompt.set_cursor(end);
        agent.prompt.insert_image(test_pasted_png()).expect("chip");
    }
    let composed = app.agents[&id].prompt.text().to_string();

    let effects = dispatch(Action::SendPrompt(composed), &mut app);
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::SendFeedback {
                feedback_text,
                images,
                ..
            }] if feedback_text == "broken thing [Image #1]" && images.len() == 1
        ),
        "expected an immediate send carrying the image, got {effects:?}"
    );
    assert_eq!(
        app.agents[&id].prompt.text(),
        "",
        "the composer is consumed by the inline command"
    );
}

/// The trace-consent stage must not lose the report's attachments: an image pasted into the pane still travels after the consent answer.
#[test]
fn feedback_trace_stage_carries_report_images() {
    use crate::app::actions::FeedbackTraceChoice;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.prompt.set_text("screenshot attached ");
    let end = agent.prompt.text().len();
    agent.prompt.set_cursor(end);
    agent.prompt.insert_image(test_pasted_png()).expect("chip");

    let outcome = agent.submit_question_answers_for_test(false);
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Enter should advance to the trace question: {outcome:?}"
    );
    assert!(
        agent
            .question_view
            .as_ref()
            .is_some_and(|qv| qv.is_feedback_trace()),
        "trace question must be up"
    );

    // Esc skips the consent question; the committed report (image included) still sends
    let outcome =
        agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    match outcome {
        InputOutcome::Action(Action::SendFeedback {
            text,
            images,
            trace: Some(FeedbackTraceChoice::NoUpload),
        }) => {
            assert_eq!(text, "screenshot attached [Image #1]");
            assert_eq!(images.len(), 1, "the attachment survives the consent stage");
        }
        other => panic!("Esc must send the committed report: {other:?}"),
    }
}

/// A trace-consent card dropped with its view (session close, agent teardown) owns its attachments' staged temp files and must delete them.
#[test]
fn feedback_trace_card_dropped_with_view_cleans_staged_temp_files() {
    use crate::app::app_view::InputOutcome;

    let mut app = test_app_with_agent();
    app.shell_feedback_trace_offer = true;
    app.agents.get_mut(&AgentId(0)).unwrap().active_pane =
        crate::app::agent_view::AgentPane::Prompt;
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );

    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("staged.png");
    std::fs::write(&staged, b"staged").unwrap();
    let mut image = test_pasted_png();
    image.staged_temp_path = Some(staged.clone());

    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.prompt.set_text("screenshot attached ");
    let end = agent.prompt.text().len();
    agent.prompt.set_cursor(end);
    agent.prompt.insert_image(image).expect("chip");

    // Enter commits the report into the trace card; the image now lives inside `LocalQuestionKind::FeedbackTrace`
    let outcome = agent.submit_question_answers_for_test(false);
    assert!(matches!(outcome, InputOutcome::Changed));
    assert!(
        agent
            .question_view
            .as_ref()
            .is_some_and(|qv| qv.is_feedback_trace()),
        "trace question must be up"
    );

    // Tear the view down without answering, as a session close would.
    agent.question_view = None;
    assert!(
        !staged.exists(),
        "a dropped consent card must release its staged files"
    );
}

/// `dispatch_send_feedback` bailing before the send (no agent view) still owns the attachments and must delete their staged temp files.
#[test]
fn send_feedback_without_agent_view_cleans_staged_temp_files() {
    let mut app = test_app_with_agent();
    app.active_view = crate::app::app_view::ActiveView::AgentDashboard;

    let dir = tempfile::tempdir().unwrap();
    let staged = dir.path().join("staged.png");
    std::fs::write(&staged, b"staged").unwrap();
    let mut image = test_pasted_png();
    image.staged_temp_path = Some(staged.clone());

    let effects = dispatch(
        Action::SendFeedback {
            text: "it broke".into(),
            images: vec![image].into(),
            trace: None,
        },
        &mut app,
    );
    assert!(effects.is_empty(), "the send must bail: {effects:?}");
    assert!(
        !staged.exists(),
        "a bailed send must release its staged files"
    );
}

/// Driven through the key handler: the pane keeps input focus, so an Esc falling through to the shared commit path leaves the user stuck in the box.
#[test]
fn feedback_pane_esc_key_dismisses_and_drops_the_report() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = app_with_feedback_pane("half-written report");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.handle_question_key_for_test(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    assert!(agent.question_view.is_none(), "Esc must close the pane");
    assert_eq!(
        agent.prompt.text(),
        "",
        "the report stays out of the composer, which sends to the model"
    );
}

/// Dismissing gives the pre-slash draft back untouched, and the report goes nowhere near it.
#[test]
fn feedback_pane_dismiss_leaves_the_composer_alone() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("draft from before");
    dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("the report");
    app.agents
        .get_mut(&id)
        .unwrap()
        .submit_question_answers_for_test(true);

    assert_eq!(
        app.agents[&id].prompt.text(),
        "draft from before",
        "the pre-slash draft comes back untouched"
    );

    dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    assert_eq!(
        app.agents[&id]
            .question_view
            .as_ref()
            .unwrap()
            .feedback_report(),
        "",
        "reopening starts empty"
    );
}

/// An ACP question displacing the pane drops the report, and must not push it into the composer on the way out.
#[test]
fn acp_question_displacing_feedback_pane_drops_the_report() {
    let mut app = app_with_feedback_pane("report in progress");
    let id = AgentId(0);

    let (args, _rx) = make_ask_user_question_args("acp-driven-question");
    assert!(crate::app::acp_handler::handle_ask_user_question(
        args, &mut app
    ));

    let agent = &app.agents[&id];
    assert_eq!(
        agent
            .question_view
            .as_ref()
            .expect("ACP question is now active")
            .tool_call_id,
        "acp-driven-question"
    );
    assert_eq!(
        agent.prompt.text(),
        "",
        "the displaced report must not land in the composer, which sends to the model"
    );
}

/// Ctrl+C on the feedback pane follows the composer: clear the report, then dismiss once the box is empty.
/// It never parks the pane in navigation.
#[test]
fn feedback_pane_ctrl_c_clears_then_dismisses() {
    use crate::views::question_view::QuestionFocus;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let mut app = app_with_feedback_pane("typed before ctrl-c");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();

    let outcome = agent.handle_question_key_for_test(&ctrl_c);
    let qv = agent.question_view.as_ref().expect("pane stays open");
    assert_eq!(qv.focus, QuestionFocus::InputMode);
    assert_eq!(qv.feedback_report(), "", "first Ctrl+C clears the report");
    assert_eq!(agent.prompt.text(), "");
    assert!(
        matches!(outcome, crate::app::app_view::InputOutcome::Changed),
        "clearing is a redraw, not a send: {outcome:?}"
    );

    agent.handle_question_key_for_test(&ctrl_c);
    assert!(
        agent.question_view.is_none(),
        "Ctrl+C on an empty box dismisses the pane"
    );
}

/// Clicking outside the box keeps the report box up. There is no question card to fall back to.
#[test]
fn feedback_pane_click_outside_keeps_input_focus() {
    use crate::views::question_view::QuestionFocus;
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    let mut app = app_with_feedback_pane("mid-report");
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.handle_question_mouse_for_test(&MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    });

    let qv = agent.question_view.as_ref().expect("pane stays open");
    assert_eq!(qv.focus, QuestionFocus::InputMode);
    assert_eq!(qv.feedback_report(), "mid-report");
}

/// A permission blanks the composer and holds its text, so closing the pane has to hand the draft to that stash.
/// Otherwise the permission restores the report into the composer later, which is the one place it must never reach.
#[test]
fn permission_holding_the_composer_gets_the_draft_back_not_the_report() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    app.agents.get_mut(&id).unwrap().active_pane = crate::app::agent_view::AgentPane::Prompt;
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("pre-slash draft");
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );

    let agent = app.agents.get_mut(&id).unwrap();
    agent.prompt.set_text("report the permission interrupted");
    // What a permission enqueue does: take the composer's text and blank it.
    agent.permission_stashed_prompt = Some(agent.prompt.stash());
    agent.prompt.set_text("");

    agent.handle_question_key_for_test(&crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    ));

    assert!(agent.question_view.is_none(), "Esc closes the pane");
    assert_eq!(
        agent
            .permission_stashed_prompt
            .as_ref()
            .map(|s| s.text.as_str()),
        Some("pre-slash draft"),
        "the permission must hand back the draft, not the report"
    );
}

/// Pane submit must not wipe a stashed pre-`/feedback` draft.
#[test]
fn send_feedback_preserves_composer_draft() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("keep this draft");
    }

    let effects = dispatch(
        Action::SendFeedback {
            text: "report".into(),
            images: Default::default(),
            trace: Some(crate::app::actions::FeedbackTraceChoice::NoUpload),
        },
        &mut app,
    );
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::SendFeedback {
                feedback_text,
                ..
            }] if feedback_text == "report"
        ),
        "expected SendFeedback effect, got {effects:?}"
    );
    assert_eq!(
        app.agents.get(&id).unwrap().prompt.text(),
        "keep this draft",
        "composer draft must survive SendFeedback"
    );
}

#[test]
fn memory_saved_message_names_the_path_the_shell_wrote() {
    let msg = crate::app::dispatch::notes::memory_saved_message(
        "/srv/work/.fuigo/memory/proj-abc12345/MEMORY.md",
    );
    assert!(msg.starts_with("Memory saved to "), "{msg}");
    assert!(msg.contains("proj-abc12345/MEMORY.md"), "{msg}");
    assert!(
        !msg.ends_with("memory/MEMORY.md"),
        "must not claim the global file: {msg}"
    );
}

#[test]
fn memory_note_saved_error_is_shown_as_not_saved() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let before = app.agents.get(&id).unwrap().scrollback.len();
    let _ = crate::app::dispatch::notes::handle_memory_note_saved(
        &mut app,
        id,
        Err("temporary folder, so the note was not saved".to_owned()),
    );
    assert!(app.agents.get(&id).unwrap().scrollback.len() > before);
    let msg = crate::app::dispatch::notes::memory_save_failed_message(
        "temporary folder, so the note was not saved",
    );
    assert!(msg.contains("not saved"), "{msg}");
}

fn sized_png(bytes: usize) -> crate::prompt_images::PastedImage {
    let mut image = crate::app::agent_view::test_fixtures::test_pasted_image();
    image.byte_len = bytes;
    image
}

/// Images past the side-question cap are cut; the user, not only the model, is told.
#[test]
fn btw_over_the_image_cap_tells_the_user() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let effects = dispatch(
        Action::SendBtw {
            question: "what are these".into(),
            images: vec![sized_png(40_000_000), sized_png(20_000_000)],
        },
        &mut app,
    );
    assert!(
        matches!(effects.as_slice(), [Effect::SendBtw { .. }]),
        "{effects:?}"
    );
    let toast = app.agents[&id].toast.as_ref().map(|(m, _)| m.clone());
    assert_eq!(
        toast.as_deref(),
        Some("1 attached image(s) were not included (over the 50MB side-question limit).")
    );
}

#[test]
fn btw_over_the_image_cap_in_minimal_mode_writes_a_transcript_line() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.screen_mode = crate::app::ScreenMode::Minimal;
    dispatch(
        Action::SendBtw {
            question: "what are these".into(),
            images: vec![sized_png(40_000_000), sized_png(20_000_000)],
        },
        &mut app,
    );
    assert!(app.agents[&id].toast.is_none());
    assert_eq!(
        last_system_text(&app, id),
        "1 attached image(s) were not included (over the 50MB side-question limit)."
    );
}

/// With no session the side question never goes out, and its images go with it: say so.
#[test]
fn btw_without_a_session_says_its_images_were_dropped() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.session_id = None;
    let effects = dispatch(
        Action::SendBtw {
            question: "what is this".into(),
            images: vec![sized_png(10)],
        },
        &mut app,
    );
    assert!(effects.is_empty());
    let toast = app.agents[&id].toast.as_ref().map(|(m, _)| m.clone());
    assert!(
        toast
            .as_deref()
            .is_some_and(|t| t.contains("attached image(s) were not sent")),
        "{toast:?}"
    );
}

/// Ctrl+Y on a question card must not close it unanswered; while typing an answer it pastes back text cut with Ctrl+K.
#[test]
fn ctrl_y_on_question_card_does_not_close_and_yanks_in_input_mode() {
    use crate::views::question_view::QuestionFocus;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let _ = dispatch(
        Action::OpenFeedbackPane {
            prefill: None,
            images: Default::default(),
        },
        &mut app,
    );
    let agent = app.agents.get_mut(&id).unwrap();
    let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
    // Navigation focus: closing is off the table
    agent.question_view.as_mut().unwrap().focus = QuestionFocus::Navigation;
    agent.handle_question_key_for_test(&ctrl('y'));
    assert!(
        agent.question_view.is_some(),
        "Ctrl+Y must not close the card"
    );
    // Input focus: kill then yank restores the text
    agent.question_view.as_mut().unwrap().focus = QuestionFocus::InputMode;
    agent.prompt.set_text("cut me");
    agent.handle_question_key_for_test(&ctrl('a'));
    agent.handle_question_key_for_test(&ctrl('k'));
    assert_eq!(agent.prompt.text(), "");
    agent.handle_question_key_for_test(&ctrl('y'));
    assert!(
        agent.question_view.is_some(),
        "Ctrl+Y must not close the card"
    );
    assert_eq!(
        agent.prompt.text(),
        "cut me",
        "Ctrl+Y pastes the cut text back"
    );
}

fn history_done(
    id: AgentId,
    binding_epoch: u32,
    result: Result<BtwSavedHistory, String>,
) -> Action {
    Action::TaskComplete(TaskResult::BtwHistoryLoaded {
        agent_id: id,
        binding_epoch,
        result,
    })
}

fn held_question_app() -> (AppView, AgentId, u32) {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    if agent.session.session_id.is_none() {
        agent.bind_session_id(acp::SessionId::new("held-sid"));
    }
    agent.btw_history_pending = true;
    agent
        .session
        .enqueue_side_question("held question", Vec::new(), Vec::new(), false);
    let epoch = agent.session_binding_epoch;
    (app, id, epoch)
}

fn sends_btw(effects: &[Effect]) -> bool {
    effects.iter().any(|e| matches!(e, Effect::SendBtw { .. }))
}

/// R-415: the bridge fails lost requests BEFORE the status change, so the failure arrives with `reconnect_pending` still false.
#[test]
fn r415_history_lost_with_the_connection_keeps_the_question_held_for_the_next_connection() {
    let (mut app, id, epoch) = held_question_app();
    let lost = crate::acp::leader_bridge::LOST_REQUEST_ERROR_MESSAGE.to_string();
    assert!(!app.reconnect_pending);
    let effects = dispatch(history_done(id, epoch, Err(lost)), &mut app);
    assert!(
        !sends_btw(&effects),
        "no send into a dead connection: {effects:?}"
    );
    assert_eq!(app.agents[&id].session.pending_prompts.len(), 1);
    assert!(!app.agents[&id].btw_history_loaded);

    // The status change arrives second, then the connection comes back: nothing releases the row until history is asked again.
    app.reconnect_pending = true;
    app.reconnect_pending = false;
    assert!(super::super::notes::release_held_btw_after_load(&mut app, id).is_empty());
    assert_eq!(app.agents[&id].session.pending_prompts.len(), 1);

    let agent = app.agents.get_mut(&id).unwrap();
    let fetch = super::super::notes::fetch_btw_history_after_load(agent);
    let Some(Effect::FetchBtwHistory { binding_epoch, .. }) = fetch else {
        panic!("the next connection must ask for history again, got {fetch:?}");
    };
    let effects = dispatch(
        history_done(id, binding_epoch, Ok(Default::default())),
        &mut app,
    );
    assert!(
        sends_btw(&effects),
        "the answer releases the held question: {effects:?}"
    );
    assert!(app.agents[&id].session.pending_prompts.is_empty());
}

#[test]
fn r415_history_failure_on_a_healthy_connection_is_final_and_releases_the_question() {
    let (mut app, id, epoch) = held_question_app();
    let effects = dispatch(history_done(id, epoch, Err("bad payload".into())), &mut app);
    assert!(
        sends_btw(&effects),
        "nothing may stay held forever: {effects:?}"
    );
    assert!(app.agents[&id].btw_history_loaded);
}

#[test]
fn r415_first_history_does_not_duplicate_answers_already_shown_live() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let first = send_btw(&mut app, "first");
    answer_btw(&mut app, first, "live answer");
    let agent = app.agents.get_mut(&id).unwrap();
    agent.btw_history_pending = true;
    let epoch = agent.session_binding_epoch;
    let saved = |question: &str, answer: &str| BtwSavedAnswer {
        question: question.into(),
        answer: answer.into(),
    };
    dispatch(
        history_done(
            id,
            epoch,
            Ok(BtwSavedHistory {
                truncated: None,
                answers: vec![
                    saved("older", "older answer"),
                    saved("first", "live answer"),
                ],
            }),
        ),
        &mut app,
    );
    let texts: Vec<_> = app.agents[&id]
        .btw_tabs
        .iter()
        .map(|tab| match &tab.state {
            BtwOverlayState::Done {
                question, content, ..
            } => (question.clone(), content.text()),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        texts,
        vec![
            ("older".to_string(), "older answer".to_string()),
            ("first".to_string(), "live answer".to_string()),
        ]
    );
}

#[test]
fn r420_saved_answers_match_whole_questions_only() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let live = send_btw(&mut app, "status");
    answer_btw(&mut app, live, "same answer");
    let notice = "2 attached image(s) were not included (over the 50MB side-question limit).";
    let saved = |question: &str| BtwSavedAnswer {
        question: question.into(),
        answer: "same answer".into(),
    };
    let agent = app.agents.get_mut(&id).unwrap();
    agent.btw_history_pending = true;
    let epoch = agent.session_binding_epoch;
    dispatch(
        history_done(
            id,
            epoch,
            Ok(BtwSavedHistory {
                truncated: None,
                // "status?" is another question; "status" plus the exact image notice is the live one.
                answers: vec![saved("status?"), saved(&format!("status\n\n{notice}"))],
            }),
        ),
        &mut app,
    );
    let questions: Vec<_> = app.agents[&id]
        .btw_tabs
        .iter()
        .map(|tab| match &tab.state {
            BtwOverlayState::Done { question, .. } => question.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(questions, vec!["status?".to_string(), "status".to_string()]);
}

/// Saved questions match their live tab whatever sits before the image notice (extra blank lines, an older doubled notice),
/// and another question never does.
#[test]
fn saved_answers_with_odd_notice_spacing_still_match_the_live_tab() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    for _ in 0..2 {
        let live = send_btw(&mut app, "status");
        answer_btw(&mut app, live, "same answer");
    }
    let one = "1 attached image(s) were not included (over the 50MB side-question limit).";
    let saved = |question: String| BtwSavedAnswer {
        question,
        answer: "same answer".into(),
    };
    let agent = app.agents.get_mut(&id).unwrap();
    agent.btw_history_pending = true;
    let epoch = agent.session_binding_epoch;
    dispatch(
        history_done(
            id,
            epoch,
            Ok(BtwSavedHistory {
                truncated: None,
                answers: vec![
                    saved(format!("status\n\n\n\n{one}")),
                    saved(format!("status\n\n{one}\n\n{one}")),
                    saved("status?".into()),
                ],
            }),
        ),
        &mut app,
    );
    let questions: Vec<_> = app.agents[&id]
        .btw_tabs
        .iter()
        .map(|tab| match &tab.state {
            BtwOverlayState::Done { question, .. } => question.clone(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(questions, ["status?", "status", "status"]);
}
