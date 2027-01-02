//! Tests for prompt and bash submission, queueing, and interject shims.

use super::*;

fn app_with_picture_follow_up_to_stopped_queue() -> AppView {
    let mut app = test_app_with_agent();
    app.leader_mode = true;
    let id = AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    let stopped = crate::app::prompt_queue::QueueEntryWire {
        id: "stopped".into(),
        version: 0,
        owner: Some("window".into()),
        last_editor: None,
        kind: fuigo_shell::session::prompt_queue::STOPPED_PROMPT_KIND.into(),
        send_as_text: false,
        text: "earlier message".into(),
        combined_texts: None,
        position: 0,
    };
    agent.shared_queue.push(stopped.clone());
    app.shared_prompt_queues
        .insert("test-session".into(), vec![stopped]);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.enqueue_command("/compact".into());
    agent.prompt.set_text("next message ");
    agent.prompt.set_cursor("next message ".len());
    agent
        .prompt
        .insert_image(crate::app::agent_view::test_fixtures::test_pasted_image())
        .unwrap();
    app
}

#[test]
fn picture_follow_up_releases_the_stopped_queue_without_jumping_it() {
    let mut app = app_with_picture_follow_up_to_stopped_queue();
    let id = AgentId(0);
    let text = app.agents[&id].prompt.text().to_owned();
    let effects = dispatch(Action::SendPrompt(text.clone()), &mut app);
    assert!(matches!(
        effects.as_slice(),
        [Effect::ResumeStoppedQueue { session_id }] if session_id.0.as_ref() == "test-session"
    ));
    let agent = &app.agents[&id];
    assert!(agent.session.state.is_idle());
    assert_eq!(agent.shared_queue[0].id, "stopped");
    assert_eq!(agent.session.pending_prompts[0].text.as_str(), "/compact");
    assert_eq!(agent.session.pending_prompts[1].text.as_str(), text);
    assert_eq!(agent.session.pending_prompts[1].images.len(), 1);
}

#[test]
fn picture_follow_up_resumes_stopped_queue_once_after_model_switch_settles() {
    use fuigo_shell::agent::config::ModelSwitchIncompatibleAgentError;

    for result in [
        Ok(()),
        Err(SwitchModelError::Other("switch refused".into())),
        Err(SwitchModelError::IncompatibleAgent {
            error: ModelSwitchIncompatibleAgentError {
                code: "MODEL_SWITCH_INCOMPATIBLE_AGENT".into(),
                active_agent_type: "current".into(),
                required_agent_type: "different".into(),
                model_id: "new-model".into(),
                suggestion: "start_new_session".into(),
            },
            prev_model_id: None,
        }),
    ] {
        let mut app = app_with_picture_follow_up_to_stopped_queue();
        let id = AgentId(0);
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.model_switch_pending = true;
        let text = agent.prompt.text().to_owned();
        assert!(dispatch(Action::SendPrompt(text), &mut app).is_empty());
        assert!(dispatch(Action::SendPrompt("later".into()), &mut app).is_empty());

        let complete = |result| {
            Action::TaskComplete(TaskResult::SwitchModelComplete {
                agent_id: id,
                model_id: acp::ModelId::new("new-model"),
                effort: None,
                result,
                prev_model_id: None,
            })
        };
        let effects = dispatch(complete(result), &mut app);
        assert_eq!(
            effects
                .iter()
                .filter(|effect| matches!(
                    effect,
                    Effect::ResumeStoppedQueue { session_id } if session_id.0.as_ref() == "test-session"
                ))
                .count(),
            1,
        );
        assert!(
            !dispatch(complete(Ok(())), &mut app)
                .iter()
                .any(|effect| matches!(effect, Effect::ResumeStoppedQueue { .. }))
        );
        let agent = &app.agents[&id];
        assert_eq!(agent.session.pending_prompts[0].text.as_str(), "/compact");
        assert_eq!(agent.session.pending_prompts[1].images.len(), 1);
        assert_eq!(agent.session.pending_prompts[2].text.as_str(), "later");
    }
}

#[tokio::test]
async fn send_now_turn_error_after_adoption_does_not_requeue_the_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    let mut effects = dispatch(
        Action::SendPromptNow {
            text: "send once".into(),
            images: vec![crate::app::agent_view::test_fixtures::test_pasted_image()],
            chip_elements: Vec::new(),
            image_notice: None,
        },
        &mut app,
    );
    let [Effect::SendPromptNow { prompt_id, .. }] = effects.as_slice() else {
        panic!("expected one Send Now");
    };
    let prompt_id = prompt_id.clone();
    app.agents
        .get_mut(&id)
        .unwrap()
        .adopt_running_prompt(prompt_id);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tasks = tokio::task::JoinSet::new();
    crate::app::effects::execute(
        effects.remove(0),
        &mut tasks,
        &tx,
        std::path::Path::new("."),
        &crate::app::effects::SessionFlags::default(),
        &progress_tx,
    );
    let fuigo_acp_lib::AcpAgentMessage::Prompt(args) = rx.recv().await.unwrap() else {
        panic!("expected a prompt request");
    };
    args.response_tx
        .send(Err(fuigo_acp_lib::acp_internal_error(
            "No space left on device",
        )
        .data(serde_json::json!({ "promptCommitted": true }))))
        .unwrap();
    let result = tasks.join_next().await.unwrap().unwrap();
    assert!(matches!(
        &result,
        TaskResult::SendPromptNowFailed { blocks: None, .. }
    ));
    let effects = dispatch(Action::TaskComplete(result), &mut app);
    assert!(app.agents[&id].session.pending_prompts.is_empty());
    assert!(!effects.iter().any(|effect| matches!(
        effect,
        Effect::SendPrompt { .. } | Effect::SendPromptBlocks { .. } | Effect::SendPromptNow { .. }
    )));
}

/// Sending a prompt is a submit: it retires the active ephemeral tip.
#[test]
fn send_prompt_clears_active_ephemeral_tip() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    let _ = agent.ephemeral_tip.show(
        crate::tips::EphemeralTip::new("t", ratatui::text::Line::from("hint")),
        &mut std::collections::HashMap::new(),
    );
    assert!(agent.ephemeral_tip.is_active());

    let _ = dispatch(Action::SendPrompt("hello".into()), &mut app);
    assert!(
        !app.agents.get(&id).unwrap().ephemeral_tip.is_active(),
        "prompt submit must clear the tip"
    );
}

#[test]
fn doctor_fix_list_and_plan_dispatch_as_background_effects() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let list = dispatch_doctor(crate::slash::command::DoctorRequest::ListFixes, &mut app);
    assert!(matches!(
        list.as_slice(),
        [Effect::PlanDoctorFix {
            target,
            request: crate::slash::command::DoctorRequest::ListFixes,
            ..
        }] if target.agent_id == id
            && target.session_id == app.agents[&id].session.session_id
            && target.cwd == app.agents[&id].session.cwd
    ));

    let fix = dispatch_doctor(
        crate::slash::command::DoctorRequest::Fix(crate::diagnostics::SSH_WRAP_ID),
        &mut app,
    );
    assert!(matches!(
        fix.as_slice(),
        [Effect::PlanDoctorFix {
            request: crate::slash::command::DoctorRequest::Fix(id),
            ..
        }] if *id == crate::diagnostics::SSH_WRAP_ID
    ));
}

fn target_for(app: &AppView, id: AgentId) -> crate::app::actions::DoctorFixTarget {
    crate::app::actions::DoctorFixTarget {
        agent_id: id,
        session_id: app.agents[&id].session.session_id.clone(),
        session_binding_epoch: app.agents[&id].session_binding_epoch,
        cwd: app.agents[&id].session.cwd.clone(),
    }
}

fn doctor_question_app(temp: &std::path::Path) -> AppView {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().prompt.set_text("draft");
    let target = target_for(&app, id);
    super::super::prompt::open_doctor_fix_question(
        &mut app,
        target,
        Box::new(crate::diagnostics::test_fix_plan(temp)),
    );
    app
}

#[test]
fn doctor_fix_modal_stashes_prompt_and_confirms_exactly_one_apply() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = doctor_question_app(temp.path());
    let id = AgentId(0);
    assert_eq!(app.agents[&id].prompt.text(), "");
    let outcome = app
        .agents
        .get_mut(&id)
        .unwrap()
        .handle_question_key_for_test(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
    let crate::app::app_view::InputOutcome::Action(action) = outcome else {
        panic!("confirm must produce an action: {outcome:?}");
    };
    let effects = dispatch(action, &mut app);
    assert_eq!(app.agents[&id].prompt.text(), "draft");
    assert!(matches!(
        effects.as_slice(),
        [Effect::ApplyDoctorFix { .. }]
    ));
}

#[test]
fn doctor_fix_confirm_rejects_changed_session_or_cwd() {
    let temp = tempfile::tempdir().unwrap();
    for mutate in ["session", "cwd"] {
        let mut app = doctor_question_app(temp.path());
        let id = AgentId(0);
        let outcome = app
            .agents
            .get_mut(&id)
            .unwrap()
            .handle_question_key_for_test(&crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ));
        let crate::app::app_view::InputOutcome::Action(action) = outcome else {
            panic!("confirm must produce an action: {outcome:?}");
        };
        if mutate == "session" {
            app.agents
                .get_mut(&id)
                .unwrap()
                .bind_session_id("changed".into());
        } else {
            app.agents.get_mut(&id).unwrap().session.cwd = std::path::PathBuf::from("/changed");
        }
        let effects = dispatch(action, &mut app);
        assert!(effects.is_empty(), "{mutate}");
        assert_eq!(app.agents[&id].prompt.text(), "draft", "{mutate}");
        assert!(
            last_system_text(&app, id).contains("session changed"),
            "{mutate}"
        );
    }
}

#[test]
fn doctor_fix_promoted_target_allows_confirm_and_apply() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = doctor_question_app(temp.path());
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().unbind_session_id();
    let epoch = app.agents[&id].session_binding_epoch;
    let question = app
        .agents
        .get_mut(&id)
        .unwrap()
        .question_view
        .as_mut()
        .unwrap();
    let Some(crate::views::question_view::LocalQuestionKind::DoctorFix { target, .. }) =
        question.local_kind.as_mut()
    else {
        panic!("doctor modal expected");
    };
    target.session_id = None;
    target.session_binding_epoch = epoch;
    app.agents
        .get_mut(&id)
        .unwrap()
        .bind_session_id("bound".into());
    let outcome = app
        .agents
        .get_mut(&id)
        .unwrap()
        .handle_question_key_for_test(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
    let crate::app::app_view::InputOutcome::Action(action) = outcome else {
        panic!("confirm must produce an action: {outcome:?}");
    };
    let effects = dispatch(action, &mut app);
    assert!(matches!(
        effects.as_slice(),
        [Effect::ApplyDoctorFix { target, .. }]
            if target.session_id == app.agents[&id].session.session_id
    ));
}

#[test]
fn doctor_fix_none_target_rejects_cwd_change() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = doctor_question_app(temp.path());
    let id = AgentId(0);
    let epoch = app.agents[&id].session_binding_epoch;
    let question = app
        .agents
        .get_mut(&id)
        .unwrap()
        .question_view
        .as_mut()
        .unwrap();
    let Some(crate::views::question_view::LocalQuestionKind::DoctorFix { target, .. }) =
        question.local_kind.as_mut()
    else {
        panic!("doctor modal expected");
    };
    target.session_id = None;
    target.session_binding_epoch = epoch;
    let outcome = app
        .agents
        .get_mut(&id)
        .unwrap()
        .handle_question_key_for_test(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
    let crate::app::app_view::InputOutcome::Action(action) = outcome else {
        panic!("confirm must produce an action: {outcome:?}");
    };
    app.agents.get_mut(&id).unwrap().session.cwd = std::path::PathBuf::from("/changed");
    assert!(dispatch(action, &mut app).is_empty());
    assert!(last_system_text(&app, id).contains("session changed"));
}

#[test]
fn doctor_fix_background_confirm_keeps_original_target() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = doctor_question_app(temp.path());
    let initiator = AgentId(0);
    let original = target_for(&app, initiator);
    let outcome = app
        .agents
        .get_mut(&initiator)
        .unwrap()
        .handle_question_key_for_test(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
    let crate::app::app_view::InputOutcome::Action(action) = outcome else {
        panic!("confirm must produce an action: {outcome:?}");
    };
    insert_placeholder_agent(&mut app, AgentId(1));
    app.active_view = ActiveView::Agent(AgentId(1));
    assert!(matches!(
        &action,
        Action::DoctorFixConfirmed { target, .. } if target == &original
    ));
    let effects = dispatch(action, &mut app);
    assert!(matches!(
        effects.as_slice(),
        [Effect::ApplyDoctorFix { target, .. }] if target == &original
    ));
}

#[test]
fn doctor_fix_cancel_routes_to_initiator_then_fallbacks() {
    let temp = tempfile::tempdir().unwrap();
    let mut app = doctor_question_app(temp.path());
    let initiator = AgentId(0);
    let outcome = app
        .agents
        .get_mut(&initiator)
        .unwrap()
        .handle_question_key_for_test(&crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ));
    let crate::app::app_view::InputOutcome::Action(action) = outcome else {
        panic!("cancel must produce an action: {outcome:?}");
    };
    insert_placeholder_agent(&mut app, AgentId(1));
    app.active_view = ActiveView::Agent(AgentId(1));
    assert!(dispatch(action, &mut app).is_empty());
    assert_eq!(last_system_text(&app, initiator), "Fix cancelled.");

    let target = target_for(&app, initiator);
    app.agents.shift_remove(&initiator);
    assert!(dispatch(Action::DoctorFixCancelled(target.clone()), &mut app).is_empty());
    assert_eq!(last_system_text(&app, AgentId(1)), "Fix cancelled.");

    app.agents.clear();
    app.active_view = ActiveView::Welcome;
    assert!(dispatch(Action::DoctorFixCancelled(target), &mut app).is_empty());
    assert_eq!(
        app.startup_warnings.last().unwrap().message,
        "Fix cancelled."
    );
}

#[test]
fn doctor_fix_all_cancel_keys_restore_prompt_without_effect() {
    let temp = tempfile::tempdir().unwrap();
    for key in [
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        ),
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('X'),
            crossterm::event::KeyModifiers::SHIFT,
        ),
    ] {
        let mut app = doctor_question_app(temp.path());
        let id = AgentId(0);
        let outcome = app
            .agents
            .get_mut(&id)
            .unwrap()
            .handle_question_key_for_test(&key);
        let crate::app::app_view::InputOutcome::Action(action) = outcome else {
            panic!("cancel must produce an action: {outcome:?}");
        };
        let effects = dispatch(action, &mut app);
        assert!(effects.is_empty());
        assert_eq!(app.agents[&id].prompt.text(), "draft");
        assert_eq!(last_system_text(&app, id), "Fix cancelled.");
    }
}

/// `/history` dispatches `OpenHistorySearch`, which opens the search panel on the active agent with the session's prompt history.
#[test]
fn open_history_search_activates_overlay_on_active_agent() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.prompt_history = vec!["earlier prompt".into()];

    let effects = dispatch(Action::OpenHistorySearch, &mut app);
    assert!(effects.is_empty());
    assert!(
        app.agents[&id].prompt.history_search.is_active(),
        "OpenHistorySearch must activate the history search overlay"
    );
}

/// Sending a bash command is a submit: it retires the active ephemeral tip.
#[test]
fn send_bash_command_clears_active_ephemeral_tip() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let agent = app.agents.get_mut(&id).unwrap();
    let _ = agent.ephemeral_tip.show(
        crate::tips::EphemeralTip::new("t", ratatui::text::Line::from("hint")),
        &mut std::collections::HashMap::new(),
    );
    assert!(agent.ephemeral_tip.is_active());

    let _ = dispatch(Action::SendBashCommand("ls".into()), &mut app);
    assert!(
        !app.agents.get(&id).unwrap().ephemeral_tip.is_active(),
        "bash submit must clear the tip"
    );
}

/// `ShowUndoTip` on a never-drawn agent is refused by the renderability gate: no tip shown, no count burned, no effects.
/// (Tip on so the renderability gate, not the per-tip gate, is what refuses.)
#[test]
fn show_undo_tip_refused_on_undrawn_agent() {
    let mut app = test_app_with_agent();
    app.contextual_hints.undo = true;
    let id = AgentId(0);

    let effects = dispatch(Action::ShowUndoTip, &mut app);
    assert!(effects.is_empty());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// `ShowUndoTip` on a drawable agent shows the tip and increments the per-session seen count in memory.
/// It emits no effects (nothing is persisted to disk).
#[test]
fn show_undo_tip_shows_and_counts_in_memory() {
    use crate::tips::clear_detector::UNDO_TIP_SEEN_KEY;
    let mut app = test_app_with_agent();
    app.contextual_hints.undo = true;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);

    let effects = dispatch(Action::ShowUndoTip, &mut app);
    assert!(app.agents[&id].ephemeral_tip.is_active());
    assert_eq!(app.tip_seen_counts.get(UNDO_TIP_SEEN_KEY), Some(&1));
    assert!(
        effects.is_empty(),
        "seen count is in-memory; nothing persisted"
    );
}

/// `ShowUndoTip` is a no-op when its per-tip gate is off: no tip shown, no count burned, even on a drawable agent.
#[test]
fn show_undo_tip_no_op_when_flag_off() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (80, 30);
    app.contextual_hints.undo = false;

    let effects = dispatch(Action::ShowUndoTip, &mut app);
    assert!(effects.is_empty());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

// ── Small-screen tip (`show_small_screen_tip` + its one-shot trigger) ──

/// `show_small_screen_tip` on a drawable agent shows the tip and increments the per-session seen count in memory.
/// Nothing is persisted; the fn returns nothing, so it cannot raise effects.
#[test]
fn show_small_screen_tip_shows_and_counts_in_memory() {
    use crate::tips::small_screen::SMALL_SCREEN_TIP_SEEN_KEY;
    let mut app = test_app_with_agent();
    app.contextual_hints.small_screen = true;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);

    crate::app::dispatch::show_small_screen_tip(&mut app);
    assert!(app.agents[&id].ephemeral_tip.is_active());
    assert_eq!(app.tip_seen_counts.get(SMALL_SCREEN_TIP_SEEN_KEY), Some(&1));
}

/// `show_small_screen_tip` is a no-op when its per-tip gate is off: no tip shown, no count burned, even on a drawable agent.
#[test]
fn show_small_screen_tip_no_op_when_flag_off() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);
    app.contextual_hints.small_screen = false;

    crate::app::dispatch::show_small_screen_tip(&mut app);
    assert!(app.tip_seen_counts.is_empty(), "no count burned");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// The trigger defers, WITHOUT consuming the one-shot, until the active view is an agent with a stable, draw-measured size.
/// The first stable in-band measure then shows the tip exactly once.
#[test]
fn small_screen_trigger_waits_for_stable_agent_measure_then_fires_once() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Welcome view: no evaluation, one-shot not consumed.
    app.active_view = ActiveView::Welcome;
    app.maybe_trigger_small_screen_tip();
    assert!(!app.small_screen_tip_evaluated);

    // Agent view, but never drawn (size (0,0)): still deferred.
    app.active_view = ActiveView::Agent(id);
    app.maybe_trigger_small_screen_tip();
    assert!(!app.small_screen_tip_evaluated);

    // Pending post-resize re-measure: still deferred.
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.last_terminal_size = (100, 24);
        agent.terminal_size_stale = true;
    }
    app.maybe_trigger_small_screen_tip();
    assert!(!app.small_screen_tip_evaluated);

    // Stable in-band measure: evaluates once and shows.
    app.agents.get_mut(&id).unwrap().terminal_size_stale = false;
    app.maybe_trigger_small_screen_tip();
    assert!(app.small_screen_tip_evaluated);
    assert!(app.agents[&id].ephemeral_tip.is_active());

    // One-shot: a later call (e.g. after a resize back into the band) is inert.
    app.agents.get_mut(&id).unwrap().ephemeral_tip.clear_all();
    app.maybe_trigger_small_screen_tip();
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// An in-band first measure whose banner row is occluded (session banner, permission ask, modal, open dropdown) defers WITHOUT consuming.
/// The show gate would refuse it, and spending the one-shot invisibly would kill the hint for the run.
/// Once the occluder clears, the next draw shows it.
#[test]
fn small_screen_trigger_defers_while_banner_row_occluded() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.last_terminal_size = (100, 24);
        agent.session_banner_active = true;
    }

    app.maybe_trigger_small_screen_tip();
    assert!(!app.small_screen_tip_evaluated, "occlusion must defer");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");

    // Occluder gone: the next draw evaluates and shows.
    app.agents.get_mut(&id).unwrap().session_banner_active = false;
    app.maybe_trigger_small_screen_tip();
    assert!(app.small_screen_tip_evaluated);
    assert!(app.agents[&id].ephemeral_tip.is_active());
}

/// An out-of-band first measure consumes the one-shot without showing, so a later resize INTO the band can never bring the tip back.
#[test]
fn small_screen_trigger_out_of_band_consumes_without_showing() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 40);

    app.maybe_trigger_small_screen_tip();
    assert!(app.small_screen_tip_evaluated, "evaluation is consumed");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");

    // Later in-band measure: still nothing (one-shot already spent).
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);
    app.maybe_trigger_small_screen_tip();
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// The small-screen tip is ambient: submitting the promote prompt right after it shows must NOT retire it.
/// A real turn takes seconds, so the submit-clear reduced the tip to a sub-second blink.
/// The edit-contextual tips keep their retire-on-submit behavior (`send_prompt_clears_active_ephemeral_tip` above pins that side).
#[test]
fn send_prompt_keeps_ambient_small_screen_tip() {
    use crate::tips::small_screen::SMALL_SCREEN_TIP_SEEN_KEY;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);

    app.maybe_trigger_small_screen_tip();
    assert!(app.agents[&id].ephemeral_tip.is_active());

    let _ = dispatch(Action::SendPrompt("hello".into()), &mut app);
    assert!(
        app.agents[&id].ephemeral_tip.is_active(),
        "ambient tip must survive the prompt submit"
    );
    assert_eq!(
        app.tip_seen_counts.get(SMALL_SCREEN_TIP_SEEN_KEY),
        Some(&1),
        "surviving the submit is the same show — no second count"
    );
}

/// Ambient TTL burns only while the tip row can paint.
/// While the row is not renderable the tick is a frozen no-op (and reports no animation demand).
/// The TTL resumes with the remaining budget once the row can paint again.
/// Edit-contextual tips keep burning regardless (pinned for contrast).
#[test]
fn ambient_tip_ttl_freezes_while_row_cannot_paint() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);
    app.maybe_trigger_small_screen_tip();

    let agent = app.agents.get_mut(&id).unwrap();
    let budget = agent.ephemeral_tip.ticks_remaining().unwrap();

    // Row cannot paint (pending post-resize re-measure): TTL frozen.
    agent.note_terminal_resize();
    assert!(
        !agent.ephemeral_tip_needs_tick(),
        "frozen tip demands no ticks"
    );
    for _ in 0..5 {
        assert!(!agent.tick_ephemeral_tip());
    }
    assert_eq!(
        agent.ephemeral_tip.ticks_remaining(),
        Some(budget),
        "occlusion must pause the ambient TTL, not burn it"
    );

    // Row paints again: TTL resumes from the same budget.
    agent.note_terminal_size((100, 24));
    assert!(agent.ephemeral_tip_needs_tick());
    assert!(!agent.tick_ephemeral_tip());
    assert_eq!(agent.ephemeral_tip.ticks_remaining(), Some(budget - 1));

    // Contrast: an edit-contextual tip keeps burning while unrenderable.
    agent.ephemeral_tip.clear_all();
    let _ = agent.ephemeral_tip.show(
        crate::tips::EphemeralTip::new("t", ratatui::text::Line::from("hint")),
        &mut std::collections::HashMap::new(),
    );
    let budget = agent.ephemeral_tip.ticks_remaining().unwrap();
    agent.note_terminal_resize();
    let _ = agent.tick_ephemeral_tip();
    assert_eq!(
        agent.ephemeral_tip.ticks_remaining(),
        Some(budget - 1),
        "edit-contextual tips keep burning while unrenderable"
    );
}

/// Pins the whole lifecycle: show at promote, survive the submit, pause under occlusion, resume, expire on the visible-time budget.
/// Exactly one seen-count for the run, and the spent one-shot never re-triggers.
#[test]
fn small_screen_tip_lifecycle_shows_once_across_submit_and_occlusion() {
    use crate::tips::small_screen::SMALL_SCREEN_TIP_SEEN_KEY;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);

    app.maybe_trigger_small_screen_tip();
    let _ = dispatch(Action::SendPrompt("hello".into()), &mut app);

    let agent = app.agents.get_mut(&id).unwrap();
    assert!(agent.ephemeral_tip.is_active());
    // Occlusion window mid-turn: frozen, then resumes.
    agent.note_terminal_resize();
    for _ in 0..200 {
        let _ = agent.tick_ephemeral_tip();
    }
    assert!(
        agent.ephemeral_tip.is_active(),
        "must not expire off-screen"
    );
    agent.note_terminal_size((100, 24));
    // Lives out the remaining visible-time budget, then expires.
    for _ in 0..300 {
        let _ = agent.tick_ephemeral_tip();
    }
    assert!(
        !agent.ephemeral_tip.is_active(),
        "expires after visible TTL"
    );

    // Expiry does not resurrect anything: one-shot spent, count capped at 1.
    app.maybe_trigger_small_screen_tip();
    assert!(!app.agents[&id].ephemeral_tip.is_active());
    assert_eq!(app.tip_seen_counts.get(SMALL_SCREEN_TIP_SEEN_KEY), Some(&1));
    assert!(app.small_screen_tip_evaluated);
}

/// The user's compact setting being ON suppresses the tip (the hint would advertise a mode they already use); the one-shot is still consumed.
#[test]
fn small_screen_trigger_suppressed_when_user_compact_on() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);
    app.current_ui.compact_mode = true;

    app.maybe_trigger_small_screen_tip();
    assert!(app.small_screen_tip_evaluated);
    assert!(!app.agents[&id].ephemeral_tip.is_active());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");
}

// ── SSH wrap tip (`show_ssh_wrap_tip` + its one-shot trigger) ──

/// `show_ssh_wrap_tip` on a drawable agent shows the tip and increments the per-session seen count in memory.
/// Nothing is persisted; the fn returns nothing, so it cannot raise effects.
#[test]
fn show_ssh_wrap_tip_shows_and_counts_in_memory() {
    use crate::tips::ssh_wrap::{SSH_WRAP_TIP_KEY, SSH_WRAP_TIP_SEEN_KEY};
    let mut app = test_app_with_agent();
    app.contextual_hints.ssh_wrap = true;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 40);

    crate::app::dispatch::show_ssh_wrap_tip(&mut app);
    assert_eq!(
        app.agents[&id].ephemeral_tip.current_key(),
        Some(SSH_WRAP_TIP_KEY)
    );
    assert_eq!(app.tip_seen_counts.get(SSH_WRAP_TIP_SEEN_KEY), Some(&1));
}

/// `show_ssh_wrap_tip` is a no-op when `contextual_hints.ssh_wrap` is off: no tip shown, no count burned, even on a drawable agent.
#[test]
fn show_ssh_wrap_tip_no_op_when_flag_off() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 40);
    app.contextual_hints.ssh_wrap = false;

    crate::app::dispatch::show_ssh_wrap_tip(&mut app);
    assert!(app.tip_seen_counts.is_empty(), "no count burned");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// The seen cap holds at one show per session even if the show fn re-runs after the first tip expired or was cleared.
#[test]
fn show_ssh_wrap_tip_respects_once_per_session_cap() {
    use crate::tips::ssh_wrap::SSH_WRAP_TIP_SEEN_KEY;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 40);

    crate::app::dispatch::show_ssh_wrap_tip(&mut app);
    app.agents.get_mut(&id).unwrap().ephemeral_tip.clear_all();
    crate::app::dispatch::show_ssh_wrap_tip(&mut app);
    assert!(
        !app.agents[&id].ephemeral_tip.is_active(),
        "second show must be seen-gated"
    );
    assert_eq!(app.tip_seen_counts.get(SSH_WRAP_TIP_SEEN_KEY), Some(&1));
}

/// The trigger defers, WITHOUT consuming the one-shot, until the active view is an agent with a stable, draw-measured size.
/// The first stable measure with the environment recommending wrap then shows it exactly once.
#[test]
fn ssh_wrap_trigger_waits_for_stable_agent_measure_then_fires_once() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Welcome view: no evaluation, one-shot not consumed.
    app.active_view = ActiveView::Welcome;
    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(!app.ssh_wrap_tip_evaluated);

    // Agent view, but never drawn (size (0,0)): still deferred.
    app.active_view = ActiveView::Agent(id);
    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(!app.ssh_wrap_tip_evaluated);

    // Pending post-resize re-measure: still deferred.
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.last_terminal_size = (100, 40);
        agent.terminal_size_stale = true;
    }
    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(!app.ssh_wrap_tip_evaluated);

    // Stable measure and recommending environment: evaluates once and shows
    app.agents.get_mut(&id).unwrap().terminal_size_stale = false;
    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(app.ssh_wrap_tip_evaluated);
    assert_eq!(
        app.agents[&id].ephemeral_tip.current_key(),
        Some(crate::tips::ssh_wrap::SSH_WRAP_TIP_KEY)
    );

    // One-shot: later calls are inert.
    app.agents.get_mut(&id).unwrap().ephemeral_tip.clear_all();
    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// A not-recommending environment (local session, wrap sink already active, or a VS Code remote) consumes the one-shot without showing.
/// Whether the environment recommends wrap cannot change while the process runs, so there is nothing to re-evaluate later.
#[test]
fn ssh_wrap_trigger_env_not_recommending_consumes_without_showing() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 40);

    app.maybe_trigger_ssh_wrap_tip_inner(false);
    assert!(app.ssh_wrap_tip_evaluated, "evaluation is consumed");
    assert!(!app.agents[&id].ephemeral_tip.is_active());
    assert!(app.tip_seen_counts.is_empty(), "no count burned");

    // The one-shot is spent: even a recommending call stays inert.
    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(!app.agents[&id].ephemeral_tip.is_active());
}

/// A busy tip slot defers WITHOUT consuming: replacing would burn the other session-load tip's once-per-session show.
/// Once the slot frees, the next draw shows the wrap tip.
#[test]
fn ssh_wrap_trigger_defers_while_tip_slot_busy() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    // In the small-screen band so the other session-load tip takes the slot first (mirrors the real draw order: the small-screen trigger runs first)
    app.agents.get_mut(&id).unwrap().last_terminal_size = (100, 24);
    app.maybe_trigger_small_screen_tip();
    assert!(app.agents[&id].ephemeral_tip.is_active());

    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(!app.ssh_wrap_tip_evaluated, "busy slot must defer");
    assert_eq!(
        app.agents[&id].ephemeral_tip.current_key(),
        Some(crate::tips::small_screen::SMALL_SCREEN_TIP_KEY),
        "the earlier tip keeps the slot"
    );

    // Slot free (the first tip expired or cleared): the next draw shows it.
    app.agents.get_mut(&id).unwrap().ephemeral_tip.clear_all();
    app.maybe_trigger_ssh_wrap_tip_inner(true);
    assert!(app.ssh_wrap_tip_evaluated);
    assert_eq!(
        app.agents[&id].ephemeral_tip.current_key(),
        Some(crate::tips::ssh_wrap::SSH_WRAP_TIP_KEY)
    );
}

#[test]
fn focus_prompt_switches_pane() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(Action::FocusPrompt, &mut app);
    assert!(effects.is_empty());
    assert_eq!(app.agents[&id].active_pane, ActivePane::Prompt);
}

#[test]
fn send_prompt_produces_effect_and_clears_input() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .textarea
        .insert_str("hello");

    let effects = dispatch(Action::SendPrompt("hello".into()), &mut app);

    // Prompt is enqueued and immediately drained (agent was idle).
    assert_eq!(effects.len(), 1);
    assert!(matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "hello"));
    assert!(app.agents[&id].prompt.text().is_empty());
    assert!(app.agents[&id].session.state.is_turn_running());
    assert_eq!(app.agents[&id].scrollback.len(), 1);
    assert_eq!(app.agents[&id].session.queue_len(), 0);
}

/// Register `pr-workflow` as an ACP-advertised skill on the agent's slash registry, mirroring the shell's available-commands sync.
/// Shared with the modes tests (`/plan <desc>` range forwarding).
pub(super) fn register_pr_workflow_skill(app: &mut AppView, id: AgentId) {
    let agent = app.agents.get_mut(&id).unwrap();
    let models = agent.session.models.clone();
    agent.prompt.sync_acp_commands(
        &[
            acp::AvailableCommand::new("pr-workflow", "PR workflow skill").meta(
                serde_json::json!({
                    "path": "/tmp/skills/pr-workflow/SKILL.md",
                    "scope": "local",
                })
                .as_object()
                .cloned(),
            ),
        ],
        None,
        &models,
    );
}

/// A plain prompt with a mid-text recognized `/skill` token drains into a token-styled user block.
/// It carries the ranges on `SendPrompt` (stamped into wire meta for replay).
#[test]
fn send_prompt_mid_text_skill_token_carries_ranges() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    register_pr_workflow_skill(&mut app, id);

    let effects = dispatch(
        Action::SendPrompt("great /pr-workflow all good now".into()),
        &mut app,
    );

    assert_eq!(effects.len(), 1);
    match &effects[0] {
        Effect::SendPrompt {
            text,
            skill_token_ranges,
            ..
        } => {
            assert_eq!(text.text, "great /pr-workflow all good now");
            assert_eq!(skill_token_ranges, &vec![6..18]);
        }
        other => panic!("expected SendPrompt, got {other:?}"),
    }
    // The drained echo block styles exactly the composer-recognized token.
    match &app.agents[&id].scrollback.get(0).unwrap().block {
        RenderBlock::UserPrompt(b) => {
            assert_eq!(b.skill_token_ranges, vec![6..18]);
        }
        other => panic!("expected UserPrompt, got {other:?}"),
    }
}

/// An unrecognized `/word` mid-text stays a plain prompt: no ranges on the block or the effect.
#[test]
fn send_prompt_unknown_token_has_empty_ranges() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(Action::SendPrompt("great /frobnicate now".into()), &mut app);

    assert_eq!(effects.len(), 1);
    match &effects[0] {
        Effect::SendPrompt {
            skill_token_ranges, ..
        } => assert!(skill_token_ranges.is_empty()),
        other => panic!("expected SendPrompt, got {other:?}"),
    }
    match &app.agents[&id].scrollback.get(0).unwrap().block {
        RenderBlock::UserPrompt(b) => assert!(b.skill_token_ranges.is_empty()),
        other => panic!("expected UserPrompt, got {other:?}"),
    }
}

/// An image-bearing prompt with token ranges: the LOCAL echo styles the token, but the wire blocks stay unstamped.
/// The image builder rewrites the text (placeholder stripping), which would shift byte offsets, so replay renders these plain (known limitation).
#[test]
fn image_prompt_with_ranges_styles_echo_but_wire_meta_absent() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        // Real constructor path, with the image attached to the queued row.
        let agent = app.agents.get_mut(&id).unwrap();
        agent
            .session
            .enqueue_prompt_with_skill_tokens("great /pr-workflow go".into(), vec![6..18]);
        agent.session.pending_prompts.back_mut().unwrap().images =
            vec![crate::app::agent_view::test_fixtures::test_pasted_image()];
    }

    let effects = dispatch(Action::DrainQueue, &mut app);

    match &app.agents[&id].scrollback.get(0).unwrap().block {
        RenderBlock::UserPrompt(b) => assert_eq!(b.skill_token_ranges, vec![6..18]),
        other => panic!("expected UserPrompt, got {other:?}"),
    }
    match &effects[0] {
        Effect::SendPromptBlocks { blocks, .. } => {
            let acp::ContentBlock::Text(tb) = &blocks[0] else {
                panic!("first block must be text");
            };
            assert!(
                tb.meta
                    .as_ref()
                    .and_then(|m| m.get("skillTokenRanges"))
                    .is_none(),
                "images path is known-plain on replay: no ranges meta"
            );
        }
        other => panic!("expected SendPromptBlocks, got {other:?}"),
    }
}

/// A leading skill invocation still takes the InjectSkill path: the drained block is a skill prompt (`display_as_skill`), not the mid-text styling.
#[test]
fn send_prompt_leading_skill_keeps_inject_skill_path() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    register_pr_workflow_skill(&mut app, id);

    let effects = dispatch(Action::SendPrompt("/pr-workflow ship it".into()), &mut app);

    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SendPromptBlocks { .. })),
        "leading skill must send structured blocks, got {effects:?}"
    );
    match &app.agents[&id].scrollback.get(0).unwrap().block {
        RenderBlock::UserPrompt(b) => {
            assert_eq!(
                b.skill_token_ranges,
                vec![0..12],
                "InjectSkill path styles the leading /pr-workflow token"
            );
            assert_eq!(b.text, "/pr-workflow ship it");
        }
        other => panic!("expected UserPrompt, got {other:?}"),
    }
}

#[test]
fn follow_up_chip_preserves_prompt_draft() {
    // A chip click submits the suggestion but must not wipe a typed draft.
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .textarea
        .insert_str("my draft");
    dispatch(Action::SubmitFollowUp("Summarize".into()), &mut app);
    assert_eq!(app.agents[&id].prompt.text(), "my draft");
}

#[test]
fn send_prompt_clears_follow_up_chips() {
    // Production turn-start path: the local queue drain clears the previous response's chips
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .apply_follow_ups("resp-1".into(), vec!["a".into()]);
    dispatch(Action::SendPrompt("hello".into()), &mut app);
    assert!(
        app.agents[&id].follow_ups.is_none(),
        "starting a turn must clear chips"
    );
}

#[test]
fn chip_submit_while_enqueued_clears_follow_up_chips() {
    // A chip click submitted while a turn is RUNNING *and* the local queue is non-empty takes the ENQUEUE path, not immediate-server-send
    // `immediate_server_send_eligible` is false whenever `pending_prompts` is non-empty
    // The clear runs for every `SubmitFollowUp` path
    // Clearing only on the immediate-send branch would leave this path with chips on screen after the user had already acted on one
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.apply_follow_ups("resp-1".into(), vec!["Summarize".into()]);
        assert!(agent.follow_ups.is_some(), "precondition: chips shown");
        // A running turn plus a non-empty local queue is NOT immediate-send eligible, so the submit is held in the local queue instead
        agent.session.state = AgentState::TurnRunning;
        agent.session.enqueue_prompt("earlier".into());
        assert!(
            !agent.session.pending_prompts.is_empty(),
            "precondition: non-empty local queue forces the enqueue path"
        );
    }

    let effects = dispatch(Action::SubmitFollowUp("Summarize".into()), &mut app);

    // Not immediate-sent: the chip text is enqueued locally (it does not produce a `SendPrompt` effect for the chip while a turn is running)
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::SendPrompt { text, .. } if text.text == "Summarize")),
        "chip must be enqueued, not immediate-sent, got {effects:?}"
    );
    // The chips are cleared on the enqueue path too
    assert!(
        app.agents[&id].follow_ups.is_none(),
        "enqueue chip path must clear chips"
    );
}

#[test]
fn send_prompt_while_running_queues_without_drain() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;

    let effects = dispatch(Action::SendPrompt("queued".into()), &mut app);

    // A plain prompt typed while a turn is running is sent IMMEDIATELY (server-authoritative) rather than held in the local drip-feed queue
    // It does NOT start a concurrent turn
    assert_eq!(effects.len(), 1);
    let pid = match &effects[0] {
        Effect::SendPrompt {
            text, prompt_id, ..
        } => {
            assert_eq!(text.text, "queued");
            prompt_id.clone()
        }
        other => panic!("expected immediate SendPrompt, got {other:?}"),
    };
    // Not in the local queue; turn state unchanged (no new turn started).
    assert_eq!(app.agents[&id].session.queue_len(), 0);
    assert!(app.agents[&id].session.state.is_turn_running());
    // Optimistic echo present in the shared queue, keyed by prompt_id.
    let q = app
        .shared_prompt_queue("test-session")
        .expect("optimistic echo present");
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].id, pid);
    assert_eq!(q[0].text, "queued");
}

#[test]
fn send_prompt_while_running_queues_on_server_when_follow_up_steer() {
    struct ResetFollowUp(crate::appearance::FollowUpBehavior);
    impl Drop for ResetFollowUp {
        fn drop(&mut self) {
            crate::appearance::cache::set_follow_up_behavior(self.0);
        }
    }
    let _reset = ResetFollowUp(crate::appearance::cache::load_follow_up_behavior());
    crate::appearance::cache::set_follow_up_behavior(crate::appearance::FollowUpBehavior::Steer);

    let mut app = test_app_with_agent();
    app.leader_mode = false;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;

    let effects = dispatch(Action::SendPrompt("steer me".into()), &mut app);
    assert!(
        matches!(
            effects.as_slice(),
            [Effect::SendPrompt { text, .. }] if text.text == "steer me"
        ),
        "Steer should server-queue, not interject yet, got {effects:?}"
    );
    assert_eq!(app.agents[&id].session.queue_len(), 0);
}

#[test]
fn send_prompt_while_running_with_follow_up_queue_stays_local_when_not_leader() {
    struct ResetFollowUp(crate::appearance::FollowUpBehavior);
    impl Drop for ResetFollowUp {
        fn drop(&mut self) {
            crate::appearance::cache::set_follow_up_behavior(self.0);
        }
    }
    let _reset = ResetFollowUp(crate::appearance::cache::load_follow_up_behavior());
    crate::appearance::cache::set_follow_up_behavior(crate::appearance::FollowUpBehavior::Queue);

    let mut app = test_app_with_agent();
    app.leader_mode = false;
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;

    let effects = dispatch(Action::SendPrompt("later".into()), &mut app);
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::SendInterject { .. })),
        "Queue must not interject mid-turn, got {effects:?}"
    );
    // Non-leader and Queue mode: local drip-feed path (not server-immediate)
    assert_eq!(app.agents[&id].session.queue_len(), 1);
}

/// With Steer, an older local drip-feed row still blocks server-immediate send.
/// Newer Enter must not interject or jump the server queue ahead of the older local prompt.
#[test]
fn send_while_running_with_pending_local_and_steer_preserves_fifo() {
    struct ResetFollowUp(crate::appearance::FollowUpBehavior);
    impl Drop for ResetFollowUp {
        fn drop(&mut self) {
            crate::appearance::cache::set_follow_up_behavior(self.0);
        }
    }
    let _reset = ResetFollowUp(crate::appearance::cache::load_follow_up_behavior());
    crate::appearance::cache::set_follow_up_behavior(crate::appearance::FollowUpBehavior::Steer);

    let mut app = test_app_with_agent();
    app.leader_mode = false;
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.session.enqueue_prompt("two".into());
        assert_eq!(agent.session.pending_prompts.len(), 1);
    }

    let effects = dispatch(Action::SendPrompt("three".into()), &mut app);
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::SendInterject { .. } | Effect::SendPrompt { .. })),
        "Steer must not bypass empty-local-queue gate, got {effects:?}"
    );
    let order: Vec<&str> = app.agents[&id]
        .session
        .pending_prompts
        .iter()
        .map(|p| p.text.as_str())
        .collect();
    assert_eq!(order, vec!["two", "three"]);
}

/// Images never ride server-immediate; with Steer they still join the local queue (no interject-on-Enter with attachments).
#[test]
fn send_prompt_with_images_while_running_and_steer_stays_local() {
    struct ResetFollowUp(crate::appearance::FollowUpBehavior);
    impl Drop for ResetFollowUp {
        fn drop(&mut self) {
            crate::appearance::cache::set_follow_up_behavior(self.0);
        }
    }
    let _reset = ResetFollowUp(crate::appearance::cache::load_follow_up_behavior());
    crate::appearance::cache::set_follow_up_behavior(crate::appearance::FollowUpBehavior::Steer);

    let mut app = test_app_with_agent();
    app.leader_mode = false;
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent
            .prompt
            .insert_image(crate::prompt_images::PastedImage {
                element_id: fuigo_ratatui_textarea::ElementId::from_raw(0),
                display_number: 0,
                mime_type: "image/png".to_owned(),
                dimensions: Some((8, 8)),
                byte_len: 1,
                encoded_bytes: Some(vec![0].into()),
                source_path: None,
                staged_temp_path: None,
                session_image_path: None,
                preview: crate::prompt_images::PromptImagePreview::default(),
            })
            .unwrap();
    }

    let effects = dispatch(Action::SendPrompt("with image".into()), &mut app);
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::SendInterject { .. } | Effect::SendPrompt { .. })),
        "images + Steer must not interject or server-send, got {effects:?}"
    );
    assert_eq!(app.agents[&id].session.queue_len(), 1);
}

/// Regression (queue reorder race): a mid-turn plain prompt must NOT jump the server queue past an older local drip-feed prompt.
/// E.g. prompts queued during "Starting session…" before the turn began: the first drains to start the turn and the rest are stranded locally.
/// An immediate-sent prompt would render/run AHEAD of the older local prompt (the merge is server-rows-first), so `[2, 3]` showed up as `[3, 2]`.
/// The new prompt must instead join the local queue behind the older one, preserving FIFO.
#[test]
fn send_while_running_with_pending_local_prompt_preserves_fifo() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        // A turn is running (prompt "1" already drained from the startup queue)
        // An older prompt ("2") is still stranded in the local drip-feed queue because it was enqueued before the turn began
        agent.session.state = AgentState::TurnRunning;
        agent.session.enqueue_prompt("two".into());
        assert_eq!(agent.session.pending_prompts.len(), 1);
    }

    // Send "3" while the queue still holds "2": it must route LOCALLY.
    let effects = dispatch(Action::SendPrompt("three".into()), &mut app);

    // No immediate server-authoritative send (no SendPrompt effect, and no drain since the turn is running)
    assert!(
        effects.is_empty(),
        "must not immediate-send while a local prompt is pending, got {effects:?}"
    );
    // "3" joined the LOCAL queue behind "2" (FIFO preserved).
    let agent = &app.agents[&id];
    let order: Vec<&str> = agent
        .session
        .pending_prompts
        .iter()
        .map(|p| p.text.as_str())
        .collect();
    assert_eq!(
        order,
        vec!["two", "three"],
        "new prompt must queue behind the older local prompt"
    );
    // No optimistic shared-queue echo was created (nothing went server-side).
    assert!(
        app.shared_prompt_queue("test-session")
            .is_none_or(|q| q.is_empty()),
        "no server-queue echo while routing locally"
    );
}

#[test]
fn turn_end_drains_next_queued_prompt() {
    // A plain prompt typed while running is sent server-authoritatively and drained by the leader, not by the local queue
    // The leader's `running_prompt_id` broadcast is modeled here by a stashed adoption that arrived before the previous turn's PromptResponse
    // The PromptResponse handler adopts it after `finish_turn`, rendering its user block
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Submit first prompt (drains immediately and starts the turn)
    let effects = dispatch(Action::SendPrompt("first".into()), &mut app);
    assert_eq!(effects.len(), 1);
    assert!(app.agents[&id].session.state.is_turn_running());

    // Submit second prompt while running: immediate server-authoritative send (no local queue entry)
    let effects = dispatch(Action::SendPrompt("second".into()), &mut app);
    let pid_second = match &effects[0] {
        Effect::SendPrompt {
            text, prompt_id, ..
        } => {
            assert_eq!(text.text, "second");
            prompt_id.clone()
        }
        other => panic!("expected immediate SendPrompt, got {other:?}"),
    };
    assert_eq!(app.agents[&id].session.queue_len(), 0);

    // Model the leader's running=second broadcast arriving before first's PromptResponse: stash the adoption (FIFO handoff race)
    app.pending_running_adoptions.insert(
        id,
        [crate::app::acp_handler::PendingRunningAdoption {
            prompt_id: pid_second.clone(),
            text: Some("second".into()),
            combined_texts: None,
            kind: "prompt".to_string(),
            turn_ended: false,
            terminal: None,
            scope: None,
        }]
        .into(),
    );

    // The turn ends: PromptResponse runs `finish_turn`, clearing current_prompt_id, then the stashed adoption is applied (turn-start shim)
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    // No re-send (the prompt was already sent at enqueue time): only the billing refresh effect
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_turn_running());
    // current_prompt_id was handed off to the second prompt for correlation.
    assert_eq!(
        app.agents[&id].session.current_prompt_id.as_deref(),
        Some(pid_second.as_str())
    );
    assert!(app.pending_running_adoptions.is_empty());
    // Scrollback: user "first", then "Worked for", then user "second"
    assert_eq!(app.agents[&id].scrollback.len(), 3);
}

/// PromptResponse FIFO handoff must forward `combined_texts` (one bubble each).
#[test]
fn prompt_response_fifo_handoff_paints_multi_bubble_combined() {
    use crate::scrollback::block::RenderBlock;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    assert!(app.agents[&id].session.state.is_turn_running());

    app.pending_running_adoptions.insert(
        id,
        [crate::app::acp_handler::PendingRunningAdoption {
            prompt_id: "p-combo".into(),
            text: Some("alpha\n\nbeta".into()),
            combined_texts: Some(vec!["alpha".into(), "beta".into()]),
            kind: "prompt".into(),
            turn_ended: false,
            terminal: None,
            scope: None,
        }]
        .into(),
    );
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    let agent = app.agents.get(&id).unwrap();
    assert_eq!(agent.session.current_prompt_id.as_deref(), Some("p-combo"));
    assert!(app.pending_running_adoptions.is_empty());
    let user_texts: Vec<_> = (0..agent.scrollback.len())
        .filter_map(|i| agent.scrollback.entry(i))
        .filter_map(|e| match &e.block {
            RenderBlock::UserPrompt(ub) => Some(ub.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(user_texts.contains(&"alpha"));
    assert!(user_texts.contains(&"beta"));
    assert!(user_texts.iter().all(|t| !t.contains("\n\n")));
}

#[test]
fn turn_end_with_empty_queue_stays_idle() {
    // Pin prompt suggestions OFF so the effect list below is deterministic regardless of the dev machine's `[ui].prompt_suggestions` config
    // Thread-local cache; see `turn_end_fetches_prompt_suggestion_when_enabled`
    crate::appearance::cache::set_prompt_suggestions(false);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    // Silent billing refresh after turn completion.
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_idle());
    // Session event "Worked for" added.
    assert_eq!(app.agents[&id].scrollback.len(), 1);
}

#[test]
fn multiple_queued_prompts_drain_one_per_turn() {
    // Deterministic effect lists; see `turn_end_with_empty_queue_stays_idle`
    crate::appearance::cache::set_prompt_suggestions(false);
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Send first (immediate drain).
    dispatch(Action::SendPrompt("a".into()), &mut app);
    // Queue two more while running (local queue path).
    enqueue_local(&mut app, id, "b");
    enqueue_local(&mut app, id, "c");
    assert_eq!(app.agents[&id].session.queue_len(), 2);

    let end_turn = || {
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: AgentId(0),
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        })
    };

    // Turn end: drain "b" and FetchBilling
    let effects = dispatch(end_turn(), &mut app);
    assert!(matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "b"));
    assert!(matches!(
        &effects[1],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert_eq!(app.agents[&id].session.queue_len(), 1);

    // Turn end: drain "c" and FetchBilling
    let effects = dispatch(end_turn(), &mut app);
    assert!(matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "c"));
    assert!(matches!(
        &effects[1],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert_eq!(app.agents[&id].session.queue_len(), 0);

    // Turn end: FetchBilling only
    let effects = dispatch(end_turn(), &mut app);
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_idle());
}

#[test]
fn prompt_response_resets_turn_state() {
    // Deterministic effect lists; see `turn_end_with_empty_queue_stays_idle`
    crate::appearance::cache::set_prompt_suggestions(false);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    // Silent billing refresh after turn completion.
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_idle());
    assert!(app.agents[&id].turn_started_at.is_none());
    // mark_turn_finished must stamp the activity anchor used by the dashboard relative-time label
    // If this regresses, rows will show "now" forever instead of advancing
    assert!(
        app.agents[&id].last_active_at.is_some(),
        "mark_turn_finished must update last_active_at"
    );
    // Session event message should be in scrollback.
    assert_eq!(app.agents[&id].scrollback.len(), 1);
}

/// Turn end with prompt suggestions enabled fires the `fuigo/suggestPrompt` fetch (before the billing refresh).
/// The loaded suggestion routes back into the agent's controller by id and generation.
#[test]
fn turn_end_fetches_prompt_suggestion_when_enabled() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert_eq!(effects.len(), 2, "suggestion fetch + billing: {effects:?}");
    let Effect::FetchPromptSuggestion {
        agent_id,
        generation,
        model,
        session_id,
    } = &effects[0]
    else {
        panic!("expected FetchPromptSuggestion first, got {effects:?}");
    };
    assert_eq!(*agent_id, id);
    assert!(session_id.is_some());
    // No `grok-4.6` in the test catalog and no env override, so `None` on the wire; the shell then uses its own `grok-4.6` default
    // Suggestion calls never use the session model
    assert_eq!(*model, None);

    // The loaded suggestion lands in the right agent's controller.
    let generation = *generation;
    dispatch(
        Action::TaskComplete(TaskResult::PromptSuggestionLoaded {
            agent_id: id,
            suggestion: Some("run the tests".into()),
            generation,
        }),
        &mut app,
    );
    assert_eq!(
        app.agents[&id].prompt.prompt_suggestion.ghost_for(""),
        Some("run the tests")
    );
}

/// A cancelled turn never suggests (the user interrupted; silence), and any previous suggestion is wiped at the turn boundary.
#[test]
fn cancelled_turn_does_not_fetch_prompt_suggestion() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent
            .prompt
            .prompt_suggestion
            .set_suggestion_for_test("stale suggestion");
    }

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::FetchPromptSuggestion { .. })),
        "cancelled turn must not fetch a suggestion: {effects:?}"
    );
    assert!(
        !app.agents[&id].prompt.prompt_suggestion.has_suggestion(),
        "turn boundary wipes any stale suggestion"
    );
}

/// A draft in the prompt means the user is already mid-thought: no fetch.
#[test]
fn turn_end_with_draft_does_not_fetch_prompt_suggestion() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent.prompt.textarea.insert_str("half-typed follow-up");
    }

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::FetchPromptSuggestion { .. })),
        "a draft suppresses the suggestion fetch: {effects:?}"
    );
}

/// The reconnect-pending early return skips the fetch gate, but the turn boundary must still wipe a stale ghost.
/// The wipe runs before the early returns.
#[test]
fn reconnect_pending_turn_end_still_wipes_prompt_suggestion() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.reconnect_pending = true;
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent
            .prompt
            .prompt_suggestion
            .set_suggestion_for_test("stale suggestion");
    }

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::FetchPromptSuggestion { .. })),
        "reconnect-pending turn end must not fetch a suggestion: {effects:?}"
    );
    assert!(
        !app.agents[&id].prompt.prompt_suggestion.has_suggestion(),
        "turn boundary wipes the stale suggestion even on the reconnect path"
    );
}

/// A non-empty server-authoritative shared queue means more queued turns are coming: no suggestion fetch.
/// Mirrors the local `pending_prompts` guard.
#[test]
fn turn_end_with_shared_queue_does_not_fetch_prompt_suggestion() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent
            .shared_queue
            .push(crate::app::prompt_queue::QueueEntryWire {
                id: "q1".into(),
                version: 1,
                owner: None,
                last_editor: None,
                kind: "prompt".into(),
                send_as_text: false,
                text: "queued server-side".into(),
                position: 0,
                combined_texts: None,
            });
    }

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::FetchPromptSuggestion { .. })),
        "a non-empty server shared queue suppresses the suggestion fetch: {effects:?}"
    );
}

/// A stale generation (a newer turn ended meanwhile) is discarded on load.
#[test]
fn stale_prompt_suggestion_generation_is_discarded() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let stale = app
        .agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .prompt_suggestion
        .begin_fetch();
    // A newer fetch supersedes the stale one.
    let _newer = app
        .agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .prompt_suggestion
        .begin_fetch();

    dispatch(
        Action::TaskComplete(TaskResult::PromptSuggestionLoaded {
            agent_id: id,
            suggestion: Some("stale".into()),
            generation: stale,
        }),
        &mut app,
    );
    assert!(!app.agents[&id].prompt.prompt_suggestion.has_suggestion());
}

/// A suggestion that loads onto an idle, empty prompt is immediately visible: its `shown` impression is latched right at load.
#[test]
fn prompt_suggestion_loaded_visible_latches_shown() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = app
        .agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .prompt_suggestion
        .begin_fetch();

    dispatch(
        Action::TaskComplete(TaskResult::PromptSuggestionLoaded {
            agent_id: id,
            suggestion: Some("run the tests".into()),
            generation,
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    assert!(agent.prompt.prompt_suggestion_visible());
    assert!(
        agent.prompt.prompt_suggestion.shown_logged(),
        "visible-at-load suggestion latches its impression immediately"
    );
}

/// A suggestion that arrives while the user has a divergent draft typed is NOT visible at load: no impression is latched.
/// The latch stays armed so the `shown` fires at first actual visibility (via the prompt key path).
/// That keeps the funnel's `shown >= accepted + dismissed` invariant.
#[test]
fn prompt_suggestion_loaded_behind_divergent_draft_defers_shown() {
    crate::appearance::cache::set_prompt_suggestions(true);
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = {
        let agent = app.agents.get_mut(&id).unwrap();
        // The user started a divergent draft while the fetch was in flight.
        agent.prompt.textarea.insert_str("x");
        agent.prompt.prompt_suggestion.begin_fetch()
    };

    dispatch(
        Action::TaskComplete(TaskResult::PromptSuggestionLoaded {
            agent_id: id,
            suggestion: Some("run the tests".into()),
            generation,
        }),
        &mut app,
    );

    let agent = app.agents.get_mut(&id).unwrap();
    assert!(
        agent.prompt.prompt_suggestion.has_suggestion(),
        "suggestion installs even when hidden by the draft"
    );
    assert!(!agent.prompt.prompt_suggestion_visible());
    assert!(
        !agent.prompt.prompt_suggestion.shown_logged(),
        "hidden-at-load suggestion must not count an impression"
    );

    // Clearing the draft makes the ghost visible; the next pass through the shared helper (key path / load path) latches the impression once
    agent.prompt.set_text("");
    agent.log_prompt_suggestion_shown_if_visible();
    assert!(agent.prompt.prompt_suggestion.shown_logged());
}

/// A context overflow (the `ContextTooLarge` block from the RetryState handler) suppresses both the redundant `TurnFailed` and the error toast.
/// Derived from the scrollback, not a session flag; the control case proves it drives suppression.
#[test]
fn prompt_response_context_overflow_suppresses_turn_failed_and_toast() {
    fn run_failed_turn(context_overflow: bool) -> (bool, bool) {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.turn_started_at = Some(std::time::Instant::now());
            if context_overflow {
                // Mirror the RetryState handler pushing the actionable block.
                agent
                    .scrollback
                    .push_block(RenderBlock::session_event(SessionEvent::ContextTooLarge));
            }
        }
        dispatch(
            Action::TaskComplete(TaskResult::PromptResponse {
                agent_id: id,
                result: Err("API error (status 500): the prompt is too long for this \
                                 model's context window"
                    .to_string()),
                http_status: None,
                verdicts: None,
                prompt_id: None,
            }),
            &mut app,
        );
        let has_turn_failed = (0..app.agents[&id].scrollback.len()).any(|idx| {
            matches!(
                app.agents[&id].scrollback.entry(idx).map(|e| &e.block),
                Some(RenderBlock::SessionEvent(ev))
                    if matches!(ev.event, SessionEvent::TurnFailed { .. })
            )
        });
        (has_turn_failed, app.deferred_notification.is_some())
    }

    // Control: with no ContextTooLarge block, PromptResponse still ends the turn with TurnFailed and a toast
    // Overflow copy in the error string must not change that
    // Only a prior ContextTooLarge banner (from RetryState `error_type=context_length`) suppresses the marker
    let (failed_block, toast) = run_failed_turn(false);
    assert!(failed_block, "baseline: a failed turn pushes TurnFailed");
    assert!(toast, "baseline: a failed turn emits an error toast");

    // With the block present, both are suppressed in favour of the actionable prompt.
    let (failed_block, toast) = run_failed_turn(true);
    assert!(
        !failed_block,
        "context overflow must suppress the redundant TurnFailed block"
    );
    assert!(!toast, "context overflow must suppress the error toast");
}

#[test]
fn prompt_response_request_failed_banner_suppresses_turn_failed_and_toast() {
    fn run_failed_turn(banner_shown: bool) -> (bool, bool) {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.turn_started_at = Some(std::time::Instant::now());
            if banner_shown {
                // Mirror the RetryState handler pushing the formatted banner.
                agent.scrollback.push_block(RenderBlock::session_event(
                    SessionEvent::RequestFailed {
                        status: Some(500),
                        headline: "Server error (500)".into(),
                        detail: "Something went wrong on our side.".into(),
                    },
                ));
            }
        }
        dispatch(
            Action::TaskComplete(TaskResult::PromptResponse {
                agent_id: id,
                result: Err("Server error (500): Something went wrong on our side.".to_string()),
                http_status: Some(500),
                verdicts: None,
                prompt_id: None,
            }),
            &mut app,
        );
        let has_turn_failed = (0..app.agents[&id].scrollback.len()).any(|idx| {
            matches!(
                app.agents[&id].scrollback.entry(idx).map(|e| &e.block),
                Some(RenderBlock::SessionEvent(ev))
                    if matches!(ev.event, SessionEvent::TurnFailed { .. })
            )
        });
        (has_turn_failed, app.deferred_notification.is_some())
    }

    let (failed_block, toast) = run_failed_turn(false);
    assert!(failed_block, "baseline: a failed turn pushes TurnFailed");
    assert!(toast, "baseline: a failed turn emits an error toast");

    let (failed_block, toast) = run_failed_turn(true);
    assert!(
        !failed_block,
        "a RequestFailed banner must suppress the redundant TurnFailed"
    );
    assert!(
        !toast,
        "a RequestFailed banner must suppress the error toast"
    );
}

/// The 401/402 race fallbacks must fire on the banner-formatted error text PromptResponse carries.
/// The RetryState notification may lose the race, so no ReAuthRequired block exists yet.
#[test]
fn prompt_response_formatted_401_suppresses_turn_failed_and_stashes_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent.session.in_flight_prompt = Some(crate::app::agent::InFlightPrompt {
            text: "resend me".into(),
            images: Vec::new(),
            scrollback_entry: crate::scrollback::entry::EntryId::new(1),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
    }
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Err("Request failed (401): Invalid or expired credentials".to_string()),
            http_status: Some(401),
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    let agent = &app.agents[&id];
    let has_turn_failed = (0..agent.scrollback.len()).any(|idx| {
        matches!(
            agent.scrollback.entry(idx).map(|e| &e.block),
            Some(RenderBlock::SessionEvent(ev))
                if matches!(ev.event, SessionEvent::TurnFailed { .. })
        )
    });
    assert!(
        !has_turn_failed,
        "401 must suppress the redundant TurnFailed"
    );
    assert_eq!(
        agent
            .reauth_stashed_prompt
            .as_ref()
            .map(|p| p.text.as_str()),
        Some("resend me"),
        "401 must stash the prompt for auto-resubmit after /login"
    );
}

/// P42 (audit round 6, M2): a refused session destination is not recoverable by `/login`, so the failed
/// prompt is never stashed for a post-login resubmit. The shell sends it with no `http_status` and no 401
/// text, under its own error kind. Both orders are covered: the PromptResponse winning the race (the prompt is
/// still in flight, which is where a 401 status or text would stash it), and the RetryState arriving first
/// (whose banner must carry the `[endpoints]` remedy and no sign-in prompt). Positive control: the same
/// harness with a real 401 stashes.
#[test]
fn prompt_response_refused_destination_is_not_stashed_for_reauth() {
    use crate::app::acp_handler::apply_session_event_for_test;
    use fuigo_shell::extensions::notification::{
        AUTH_DESTINATION_REFUSED_ERROR_TYPE, AUTH_DESTINATION_REFUSED_REMEDY, RetryState,
        SessionUpdate as FuigoSessionUpdate, auth_destination_refused_message,
    };
    let raw = auth_destination_refused_message(
        "http://127.0.0.1:9/v1",
        "  Model:     p42-model\n  Auth:      Oidc\n  Version:   1.0.21",
    );
    let kind =
        crate::app::error_display::wire_error_kind(Some(AUTH_DESTINATION_REFUSED_ERROR_TYPE));
    // The PromptResponse text as the effect layer formats the shell's typed error (no status on the wire).
    let refused_text =
        crate::app::error_display::format_request_failure(None, kind, &raw).message();
    let has = |app: &AppView, id: AgentId, want: fn(&SessionEvent) -> bool| {
        let agent = &app.agents[&id];
        (0..agent.scrollback.len()).any(|idx| {
            matches!(
                agent.scrollback.entry(idx).map(|e| &e.block),
                Some(RenderBlock::SessionEvent(ev)) if want(&ev.event)
            )
        })
    };
    let run = |retry_state_first: bool, result: String, http_status: Option<u16>| {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.turn_started_at = Some(std::time::Instant::now());
            agent.session.in_flight_prompt = Some(crate::app::agent::InFlightPrompt {
                text: "resend me".into(),
                images: Vec::new(),
                scrollback_entry: crate::scrollback::entry::EntryId::new(1),
                combined_scrollback_entries: Vec::new(),
                chip_elements: Vec::new(),
            });
            if retry_state_first {
                apply_session_event_for_test(
                    &FuigoSessionUpdate::RetryState(RetryState::Failed {
                        error_type: AUTH_DESTINATION_REFUSED_ERROR_TYPE.into(),
                        message: raw.clone(),
                        upstream: Default::default(),
                        verdicts: None,
                    }),
                    &mut agent.session,
                    &mut agent.scrollback,
                );
            }
        }
        dispatch(
            Action::TaskComplete(TaskResult::PromptResponse {
                agent_id: id,
                result: Err(result),
                http_status,
                verdicts: None,
                prompt_id: None,
            }),
            &mut app,
        );
        app
    };
    let id = AgentId(0);
    for retry_state_first in [false, true] {
        let app = run(retry_state_first, refused_text.clone(), None);
        assert!(
            app.agents[&id].reauth_stashed_prompt.is_none(),
            "retry_state_first={retry_state_first}: a refused destination must not be stashed for a post-login resubmit"
        );
        assert!(
            !has(&app, id, |ev| matches!(ev, SessionEvent::ReAuthRequired)),
            "retry_state_first={retry_state_first}: no sign-in prompt for a refused destination"
        );
        if retry_state_first {
            assert!(
                has(&app, id, |ev| matches!(
                    ev,
                    SessionEvent::RequestFailed { detail, .. }
                        if detail.contains(AUTH_DESTINATION_REFUSED_REMEDY)
                )),
                "the RetryState banner must carry the [endpoints] remedy"
            );
        }
    }
    // Positive control: a real 401 in the same harness is stashed.
    let app = run(
        false,
        "Request failed (401): Invalid or expired credentials".to_string(),
        Some(401),
    );
    assert_eq!(
        app.agents[&id]
            .reauth_stashed_prompt
            .as_ref()
            .map(|p| p.text.as_str()),
        Some("resend me"),
        "control: the harness stashes a real 401"
    );
}

#[test]
fn prompt_response_formatted_402_takes_credit_limit_path() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
    }
    // http_status field absent (older shell): the status must be recovered from the formatted text
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Err("Request failed (402): Fuigo usage balance exhausted".to_string()),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    let agent = &app.agents[&id];
    let has_turn_failed = (0..agent.scrollback.len()).any(|idx| {
        matches!(
            agent.scrollback.entry(idx).map(|e| &e.block),
            Some(RenderBlock::SessionEvent(ev))
                if matches!(ev.event, SessionEvent::TurnFailed { .. })
        )
    });
    assert!(
        !has_turn_failed,
        "a credit-limit 402 shows the upsell, not TurnFailed"
    );
}

#[test]
fn credit_limit_402_does_not_overwrite_stash_when_in_flight_cleared() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.turn_started_at = Some(std::time::Instant::now());
        agent.session.in_flight_prompt = None;
        agent.credit_limit_stashed_prompt = Some(crate::app::agent::InFlightPrompt {
            text: "kept".into(),
            images: Vec::new(),
            scrollback_entry: crate::scrollback::EntryId::new(0),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
    }
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Err("Request failed (402): Fuigo usage balance exhausted".to_string()),
            http_status: Some(402),
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    assert_eq!(
        app.agents[&id]
            .credit_limit_stashed_prompt
            .as_ref()
            .map(|p| p.text.as_str()),
        Some("kept")
    );
}

#[test]
fn prompt_response_disk_full_suppresses_turn_failed_and_toast() {
    fn run(pre_seed_disk_full: bool, with_user_echo: bool) -> (bool, bool, usize) {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.turn_started_at = Some(std::time::Instant::now());
            if pre_seed_disk_full {
                agent
                    .scrollback
                    .push_block(RenderBlock::session_event(SessionEvent::DiskFull));
            }
            if with_user_echo {
                agent
                    .scrollback
                    .push_block(RenderBlock::user_prompt("try again"));
            }
        }
        dispatch(
            Action::TaskComplete(TaskResult::PromptResponse {
                agent_id: id,
                result: Err(fuigo_fast_worktree::ENOSPC_OS_MESSAGE.to_string()),
                http_status: None,
                verdicts: None,
                prompt_id: None,
            }),
            &mut app,
        );
        let disk_fulls = (0..app.agents[&id].scrollback.len())
            .filter(|idx| {
                matches!(
                    app.agents[&id].scrollback.entry(*idx).map(|e| &e.block),
                    Some(RenderBlock::SessionEvent(ev))
                        if matches!(ev.event, SessionEvent::DiskFull)
                )
            })
            .count();
        let failed = (0..app.agents[&id].scrollback.len()).any(|idx| {
            matches!(
                app.agents[&id].scrollback.entry(idx).map(|e| &e.block),
                Some(RenderBlock::SessionEvent(ev))
                    if matches!(ev.event, SessionEvent::TurnFailed { .. })
            )
        });
        (failed, app.deferred_notification.is_some(), disk_fulls)
    }

    let (failed, toast, disk_fulls) = run(true, false);
    assert!(!failed && !toast && disk_fulls == 1);

    let (failed, toast, disk_fulls) = run(false, false);
    assert!(!failed && !toast && disk_fulls == 1);

    let (failed, toast, disk_fulls) = run(true, true);
    assert!(!failed && !toast && disk_fulls == 2);
}

#[test]
fn prompt_response_routes_idle_title_through_frame_pipeline() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnRunning;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());

    // Simulate stale title/progress escapes left over from a previous tick.
    app.pending_notification_escapes = Some("stale-busy-title".into());

    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    // The stale busy-title escapes must be replaced with idle-title escapes, not left holding the old busy title
    // The replacement goes through the frame pipeline (writer thread) in the correct order
    assert!(
        app.pending_notification_escapes
            .as_ref()
            .is_none_or(|s| !s.contains("stale-busy-title")),
        "stale notification escapes must be replaced on turn completion",
    );

    // The notification must be deferred (not fired immediately) so the terminal has at least one render frame to apply the idle title
    // The notification then reads the tab title for its subtitle
    assert!(
        app.deferred_notification.is_some(),
        "turn-complete notification must be deferred",
    );
    assert_eq!(
        app.deferred_notification.as_ref().unwrap().1,
        3,
        "deferred notification must wait >75 ms (Ghostty title debounce)",
    );
}

#[test]
fn turn_complete_notification_suppressed_when_queue_non_empty() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Start first turn.
    let effects = dispatch(Action::SendPrompt("first".into()), &mut app);
    assert_eq!(effects.len(), 1);
    assert!(app.agents[&id].session.state.is_turn_running());

    // Send a second prompt while the first is running: immediate server-authoritative send
    let effects = dispatch(Action::SendPrompt("second".into()), &mut app);
    let pid_second = match &effects[0] {
        Effect::SendPrompt { prompt_id, .. } => prompt_id.clone(),
        other => panic!("expected immediate SendPrompt, got {other:?}"),
    };
    // Model the leader's running=second broadcast arriving before first's PromptResponse (a stashed adoption: the next turn is about to start)
    app.pending_running_adoptions.insert(
        id,
        [crate::app::acp_handler::PendingRunningAdoption {
            prompt_id: pid_second,
            text: Some("second".into()),
            combined_texts: None,
            kind: "prompt".to_string(),
            turn_ended: false,
            terminal: None,
            scope: None,
        }]
        .into(),
    );

    // First turn completes; a server prompt is about to start (pending adoption), so the TurnComplete notification must be suppressed
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    // No re-send; only billing refresh. The second prompt is adopted.
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_turn_running());
    assert!(
        app.deferred_notification.is_none(),
        "notification must be suppressed while another turn is about to start",
    );
    assert!(
        app.pending_notification_escapes.is_none(),
        "idle title escapes must also be suppressed while prompt queue is non-empty",
    );

    // Second turn completes: queue is now empty, notification must fire
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    assert!(
        app.deferred_notification.is_some(),
        "notification must fire when prompt queue is empty",
    );
}

/// Regression: cancelling while prompts are queued must hand the queue to the agent untouched.
/// The FRONT queued prompt runs next (promoted server-side) and the rest stay queued in order.
/// The authoritative `fuigo/queue/changed` rebroadcast (not client-side prediction) updates the mirror.
/// Nothing resurrects or reorders.
#[test]
fn cancel_hands_queue_to_agent_without_reordering() {
    use crate::app::prompt_queue::{QueueChanged, QueueEntryWire};

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let sid = "test-session".to_string();

    // Running turn (`p-run`) plus three prompts typed while running
    // They exist as optimistic echoes (no confirming broadcast yet) and are mirrored into `agent.shared_queue`
    // That is exactly how the immediate-send path leaves things
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.session.current_prompt_id = Some("p-run".into());
    }
    app.push_optimistic_prompt_echo(&sid, "q1", "one", "prompt");
    app.push_optimistic_prompt_echo(&sid, "q2", "two", "prompt");
    app.push_optimistic_prompt_echo(&sid, "q3", "three", "prompt");
    {
        let snapshot = app.shared_prompt_queue(&sid).cloned().unwrap();
        app.agents.get_mut(&id).unwrap().shared_queue = snapshot;
    }

    // Cancel: the input stays empty and no queued prompt is dropped client-side; the agent promotes the front (q1) and rebroadcasts
    let effects = dispatch(Action::CancelTurn, &mut app);
    assert!(
        app.agents[&id].prompt.text().is_empty(),
        "cancel must not restore a queued prompt into the input"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::CancelTurn { .. })),
        "must emit CancelTurn, got {effects:?}"
    );
    // q1's optimistic echo is left in place: it runs next, and the broadcast (not a client-side retire) reconciles it
    assert!(
        app.optimistic_prompt_echoes
            .get(&sid)
            .is_some_and(|v| v.iter().any(|e| e.id == "q1")),
        "front prompt's optimistic echo must survive the cancel (it runs next)"
    );

    // The agent tears down p-run, promotes q1 (the front) as the running turn, and rebroadcasts the authoritative remaining queue
    // That queue is [q2, q3] with q1 running (dropped from the pending list)
    app.apply_queue_changed(QueueChanged {
        session_id: sid.clone(),
        entries: vec![
            QueueEntryWire {
                id: "q2".into(),
                version: 0,
                owner: None,
                last_editor: None,
                kind: "prompt".into(),
                send_as_text: false,
                text: "two".into(),
                position: 0,
                combined_texts: None,
            },
            QueueEntryWire {
                id: "q3".into(),
                version: 0,
                owner: None,
                last_editor: None,
                kind: "prompt".into(),
                send_as_text: false,
                text: "three".into(),
                position: 1,
                combined_texts: None,
            },
        ],
        running_prompt_id: Some("q1".into()),

        running_text: None,
        running_send_as_text: None,
        running_kind: None,
        running_combined_texts: None,
        stopped: false,
        buffered_prompt_id: None,
        withdrawn_ids: None,
    });

    // Post-broadcast the queue is exactly [q2, q3] in order; q1 is now the running turn, nothing resurrects or reorders
    let texts: Vec<String> = app
        .shared_prompt_queue(&sid)
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|e| e.text.clone())
        .collect();
    assert_eq!(
        texts,
        vec!["two".to_string(), "three".to_string()],
        "front runs next; remaining queue stays in order"
    );
}

/// Regression for the "queued message renders 2×" dup: a shell/proxy that re-keys the prompt must still reconcile the echo by kind+text.
/// (Re-keyed: the broadcast row and later `running_prompt_id` carry a DIFFERENT id than the pager's optimistic echo.)
/// Without the fallback the echo is pinned forever.
/// The message shows as a stale queue row alongside the server's copy, and then alongside the running turn's user block.
#[test]
fn rekeyed_broadcast_reconciles_optimistic_echo_by_text() {
    use crate::app::prompt_queue::{QueueChanged, QueueEntryWire};

    let mut app = test_app_with_agent();
    let sid = "test-session".to_string();

    app.push_optimistic_prompt_echo(&sid, "pager-id", "run the tests", "prompt");

    // The shell accepted the message under its own id.
    app.apply_queue_changed(QueueChanged {
        session_id: sid.clone(),
        entries: vec![QueueEntryWire {
            id: "shell-id".into(),
            version: 0,
            owner: None,
            last_editor: None,
            kind: "prompt".into(),
            send_as_text: false,
            text: "run the tests".into(),
            position: 0,
            combined_texts: None,
        }],
        running_prompt_id: None,

        running_text: None,
        running_send_as_text: None,
        running_kind: None,
        running_combined_texts: None,
        stopped: false,
        buffered_prompt_id: None,
        withdrawn_ids: None,
    });

    let rows = app.shared_prompt_queue(&sid).cloned().unwrap_or_default();
    assert_eq!(
        rows.iter().filter(|e| e.text == "run the tests").count(),
        1,
        "the re-keyed authoritative row must supersede the echo (no 2x row)"
    );
    assert!(
        !app.optimistic_prompt_echoes.contains_key(&sid),
        "the echo must be retired by the text-level reconcile"
    );

    // Same for the promote broadcast: echo pending, then the re-keyed row starts running (dropped from entries, carried as running_prompt_id)
    app.push_optimistic_prompt_echo(&sid, "pager-id-2", "second message", "prompt");
    app.apply_queue_changed(QueueChanged {
        session_id: sid.clone(),
        entries: vec![QueueEntryWire {
            id: "shell-id-2".into(),
            version: 0,
            owner: None,
            last_editor: None,
            kind: "prompt".into(),
            send_as_text: false,
            text: "second message".into(),
            position: 0,
            combined_texts: None,
        }],
        running_prompt_id: None,

        running_text: None,
        running_send_as_text: None,
        running_kind: None,
        running_combined_texts: None,
        stopped: false,
        buffered_prompt_id: None,
        withdrawn_ids: None,
    });
    app.apply_queue_changed(QueueChanged {
        session_id: sid.clone(),
        entries: vec![],
        running_prompt_id: Some("shell-id-2".into()),

        running_text: None,
        running_send_as_text: None,
        running_kind: None,
        running_combined_texts: None,
        stopped: false,
        buffered_prompt_id: None,
        withdrawn_ids: None,
    });
    assert!(
        app.shared_prompt_queue(&sid).is_none(),
        "no stale echo row may survive the promote (the turn renders the block)"
    );

    // Running-row fallback: the echo lands AFTER the broadcast that listed the re-keyed row (reconnect-replay shape)
    // The promote must retire it via the prior snapshot's kind+text, not leave it pinned forever
    app.apply_queue_changed(QueueChanged {
        session_id: sid.clone(),
        entries: vec![QueueEntryWire {
            id: "shell-id-3".into(),
            version: 0,
            owner: None,
            last_editor: None,
            kind: "prompt".into(),
            send_as_text: false,
            text: "third message".into(),
            position: 0,
            combined_texts: None,
        }],
        running_prompt_id: None,

        running_text: None,
        running_send_as_text: None,
        running_kind: None,
        running_combined_texts: None,
        stopped: false,
        buffered_prompt_id: None,
        withdrawn_ids: None,
    });
    app.push_optimistic_prompt_echo(&sid, "pager-id-3", "third message", "prompt");
    app.apply_queue_changed(QueueChanged {
        session_id: sid.clone(),
        entries: vec![],
        running_prompt_id: Some("shell-id-3".into()),

        running_text: None,
        running_send_as_text: None,
        running_kind: None,
        running_combined_texts: None,
        stopped: false,
        buffered_prompt_id: None,
        withdrawn_ids: None,
    });
    assert!(
        app.shared_prompt_queue(&sid).is_none(),
        "the promote's running row (kind+text) must retire the late echo"
    );
    assert!(
        !app.optimistic_prompt_echoes.contains_key(&sid),
        "no echo may be pinned after its message started running"
    );
}

#[test]
fn prompt_response_disarms_pending_reconcile() {
    // Healthy path: the RPC response arrives within the grace window; the marker must be disarmed so the reconcile can never double-fire
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnCancelling;
        agent.session.current_prompt_id = Some("pid-stuck".into());
    }
    arm_reconcile(
        &mut app,
        id,
        "pid-stuck",
        "cancelled",
        std::time::Duration::ZERO,
    );

    let _ = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::Cancelled).meta(
                serde_json::json!({ "promptId": "pid-stuck" })
                    .as_object()
                    .cloned(),
            )),
            http_status: None,
            verdicts: None,
            prompt_id: Some("pid-stuck".into()),
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    assert!(
        agent.pending_turn_end_reconcile.is_none(),
        "PromptResponse for the armed prompt must disarm the reconcile"
    );
    assert!(
        agent.session.state.is_idle(),
        "the normal PromptResponse teardown still runs"
    );
}

#[test]
fn prompt_response_resets_cancelling_to_idle() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnCancelling;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    // Silent billing refresh after turn completion.
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_idle());
    // Cancellation produces a "Turn cancelled" session event.
    assert_eq!(app.agents[&id].scrollback.len(), 1);
}

#[test]
fn cancel_with_queued_prompt_drains_on_completion() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Send "first": drains immediately (agent was idle)
    dispatch(Action::SendPrompt("first".into()), &mut app);
    assert!(app.agents[&id].session.state.is_turn_running());

    // Enqueue follow-up prompt while first is running (local queue path).
    enqueue_local(&mut app, id, "queued");
    assert_eq!(app.agents[&id].session.queue_len(), 1);

    // User cancels the running turn.
    let effects = dispatch(Action::CancelTurn, &mut app);
    assert_eq!(effects.len(), 1);
    assert!(app.agents[&id].session.state.is_cancelling());
    // The queued prompt remains queued until the cancelled turn finishes.
    assert_eq!(app.agents[&id].session.queue_len(), 1);

    // PromptResponse for cancelled first turn arrives.
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert_eq!(effects.len(), 2);
    assert!(matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "queued"));
    assert!(matches!(
        &effects[1],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_turn_running());
    assert_eq!(app.agents[&id].session.queue_len(), 0);
}

#[test]
fn cancel_with_empty_queue_stays_idle() {
    // When cancelled turn ends and queue is empty, behavior is unchanged.
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnCancelling;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    // Silent billing refresh after turn completion.
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_idle());
}

#[test]
fn send_prompt_stashes_in_flight_for_restore() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("hello world".into()), &mut app);
    let stash = app.agents[&id]
        .session
        .in_flight_prompt
        .as_ref()
        .expect("in-flight prompt should be stashed");
    assert_eq!(stash.text.text, "hello world");
    assert!(stash.images.is_empty());
}

#[test]
fn cancel_with_multiple_queued_prompts_drains_only_front_prompt() {
    // Cancel completion should only resume the next queued prompt, not every queued prompt at once
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Simulate: a turn was cancelled with multiple queued follow-ups.
    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnCancelling;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued-1".into());
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued-2".into());

    // PromptResponse arrives; it should send only the front queued prompt
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert_eq!(effects.len(), 2);
    assert!(matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "queued-1"));
    assert!(matches!(
        &effects[1],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_turn_running());
    assert_eq!(app.agents[&id].session.queue_len(), 1);
    assert_eq!(
        app.agents[&id].session.pending_prompts[0].text.text,
        "queued-2"
    );
}

/// All system lines in the agent's scrollback, oldest first.
fn system_lines(app: &AppView, id: AgentId) -> Vec<String> {
    let sb = &app.agents[&id].scrollback;
    (0..sb.len())
        .filter_map(|i| match sb.get(i).map(|e| &e.block) {
            Some(RenderBlock::System(sys)) => Some(sys.text.clone()),
            _ => None,
        })
        .collect()
}

/// W-TUI-14: a user cancel drops the queued `/compact` with one line; the queued prompt still drains
#[test]
fn user_cancel_removes_queued_compact_and_drains_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    dispatch(Action::SendPrompt("first".into()), &mut app);
    assert!(app.agents[&id].session.state.is_turn_running());
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_command("/compact".into());
    enqueue_local(&mut app, id, "queued");
    assert_eq!(app.agents[&id].session.queue_len(), 2);

    dispatch(Action::CancelTurn, &mut app);
    assert!(app.agents[&id].session.state.is_cancelling());

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert!(
        !effects.iter().any(|e| matches!(e, Effect::Compact { .. })),
        "a cancelled turn must not start the queued /compact, got {effects:?}"
    );
    assert!(
        matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "queued"),
        "the queued prompt still drains, got {effects:?}"
    );
    assert!(app.agents[&id].session.state.is_turn_running());
    assert_eq!(app.agents[&id].session.queue_len(), 0);
    let notices: Vec<String> = system_lines(&app, id)
        .into_iter()
        .filter(|l| l.contains("/compact"))
        .collect();
    assert_eq!(
        notices,
        vec!["Queued /compact removed: the turn was cancelled.".to_string()]
    );
}

/// W-TUI-14: a turn that ends on its own keeps the queued `/compact`, and it starts
#[test]
fn normal_turn_end_still_runs_queued_compact() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    dispatch(Action::SendPrompt("first".into()), &mut app);
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_command("/compact".into());

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    assert!(
        effects.iter().any(|e| matches!(e, Effect::Compact { .. })),
        "the queued /compact runs after a normal end, got {effects:?}"
    );
    assert_eq!(app.agents[&id].session.queue_len(), 0);
    assert!(
        !system_lines(&app, id)
            .iter()
            .any(|l| l.contains("Queued /compact removed")),
        "no removal line after a normal end"
    );
}

/// W-TUI-65: the `/compact` outcome line lands above a prompt typed while it ran
#[test]
fn compact_outcome_line_precedes_prompt_typed_during_compaction() {
    use crate::app::dispatch::queue::maybe_drain_queue;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.enqueue_command("/compact".into());
    let drain = maybe_drain_queue(agent, &mut app.pending_image_notices);
    assert!(matches!(drain.effects.as_slice(), [Effect::Compact { .. }]));

    // Typed while the compaction runs: held in the queue, no turn starts
    let effects = dispatch(Action::SendPrompt("typed during compact".into()), &mut app);
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::SendPrompt { .. })),
        "the prompt must wait for the compaction, got {effects:?}"
    );

    let effects = dispatch(
        Action::TaskComplete(TaskResult::CompactComplete {
            agent_id: id,
            result: Ok(()),
        }),
        &mut app,
    );
    assert!(
        effects.iter().any(
            |e| matches!(e, Effect::SendPrompt { text, .. } if text.text == "typed during compact")
        ),
        "the held prompt drains after the outcome, got {effects:?}"
    );

    let sb = &app.agents[&id].scrollback;
    let position = |want: fn(&RenderBlock) -> bool| {
        (0..sb.len()).find(|&i| sb.get(i).is_some_and(|e| want(&e.block)))
    };
    let outcome = position(|b| {
        matches!(b, RenderBlock::SessionEvent(ev) if matches!(ev.event, SessionEvent::CompactCompleted { .. }))
    })
    .expect("the /compact outcome line is in scrollback");
    let typed =
        position(|b| matches!(b, RenderBlock::UserPrompt(p) if p.text == "typed during compact"))
            .expect("the typed prompt's row is in scrollback");
    assert!(
        outcome < typed,
        "outcome line (index {outcome}) must precede the typed prompt (index {typed})"
    );
}

#[test]
fn cancel_drain_is_blocked_when_editing_front_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    app.agents.get_mut(&id).unwrap().session.state = AgentState::TurnCancelling;
    app.agents.get_mut(&id).unwrap().turn_started_at = Some(std::time::Instant::now());
    let queued_id = app
        .agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued-1".into());
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued-2".into());
    app.agents.get_mut(&id).unwrap().prompt_mode = PromptMode::EditingQueued {
        id: queued_id,
        original: "queued-1".into(),
        server_id: None,
        kind: crate::app::agent::QueueEntryKind::Prompt,
    };

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    // Drain blocked but billing refresh still happens.
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::FetchBilling { silent: true, .. }
    ));
    assert!(app.agents[&id].session.state.is_idle());
    assert_eq!(app.agents[&id].session.queue_len(), 2);
    assert_eq!(
        app.agents[&id].session.pending_prompts[0].text.text,
        "queued-1"
    );
    assert_eq!(
        app.agents[&id].session.pending_prompts[1].text.text,
        "queued-2"
    );
}

/// An IDLE bash submit is UNCHANGED: local enqueue and drain (no optimistic shared-queue echo).
#[test]
fn bash_while_idle_stays_on_local_path() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(Action::SendBashCommand("ls -la".into()), &mut app);
    // An idle submit locally enqueues and immediately drains, emitting SendBashCommand
    assert!(matches!(
        effects.as_slice(),
        [Effect::SendBashCommand { .. }]
    ));
    // No optimistic shared-queue echo on the local path.
    assert!(app.shared_prompt_queue("test-session").is_none());
    // Drain started the turn and set the bash-focus flag locally.
    assert!(app.agents[&id].session.state.is_turn_running());
    assert!(app.agents[&id].bash_turn);
}

/// A bash command submitted before the session binds is queued, clears the composer, and still lands in up-arrow history with its `! ` prefix.
/// It waits for the drain rather than emitting an effect.
#[test]
fn bash_before_the_session_binds_is_queued_and_recorded() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.session_id = None;

    let effects = dispatch(Action::SendBashCommand("ls -la".into()), &mut app);

    assert!(effects.is_empty(), "nothing may send yet, got {effects:?}");
    let agent = &app.agents[&id];
    assert_eq!(agent.session.queue_len(), 1, "the command must be queued");
    assert!(
        agent.prompt.text().is_empty(),
        "the composer must be cleared"
    );
    assert_eq!(
        agent.session.prompt_history.first().map(String::as_str),
        Some("! ls -la"),
        "up-arrow history must record the command"
    );
}

// ── Reconnect-pending dispatch guards ─────────────────────────────

#[test]
fn send_prompt_blocked_during_reconnect() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.reconnect_pending = true;

    let effects = dispatch(Action::SendPrompt("hello".into()), &mut app);
    assert!(effects.is_empty());
    assert_eq!(app.agents[&id].session.queue_len(), 0);
    assert!(app.agents[&id].toast.is_some());
}

#[test]
fn send_bash_command_blocked_during_reconnect() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.reconnect_pending = true;

    let effects = dispatch(Action::SendBashCommand("ls".into()), &mut app);
    assert!(effects.is_empty());
    assert_eq!(app.agents[&id].session.queue_len(), 0);
    assert!(app.agents[&id].toast.is_some());
}

#[test]
fn prompt_response_does_not_drain_during_reconnect() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    // Start a turn and enqueue a second prompt.
    dispatch(Action::SendPrompt("first".into()), &mut app);
    assert!(app.agents[&id].session.state.is_turn_running());
    enqueue_local(&mut app, id, "second");
    assert_eq!(app.agents[&id].session.queue_len(), 1);

    // Simulate reconnect_pending before PromptResponse arrives.
    app.reconnect_pending = true;
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    // "second" must NOT be drained.
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::SendPrompt { .. })),
        "should not drain queue during reconnect, got: {effects:?}"
    );
    assert_eq!(app.agents[&id].session.queue_len(), 1);
}

/// P152 (e2e lane B #2): a prompt sent while the leader is down (the bridge is reconnecting, before the new leader is up)
/// must not be handed to the dead connection, which drops it silently. It is refused with the reconnect notice and the
/// text stays in the composer so the user can resend it once the session is restored.
#[test]
fn p152_prompt_sent_while_leader_reconnecting_is_kept_not_lost() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    crate::app::leader_outage::on_leader_reconnecting(&mut app, 1);
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("keep this prompt");

    let effects = dispatch(Action::SendPrompt("keep this prompt".into()), &mut app);

    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::SendPrompt { .. })),
        "a prompt must not be sent into a dead leader connection, got: {effects:?}"
    );
    assert_eq!(
        app.agents[&id].prompt.text(),
        "keep this prompt",
        "the unsent prompt must stay in the composer for a resend"
    );
    assert_eq!(app.agents[&id].session.queue_len(), 0);
    assert_eq!(
        app.agents[&id].toast.as_ref().map(|(t, _)| t.as_str()),
        Some(super::super::prompt::RECONNECTING_NOTICE),
        "the user must be told why nothing was sent"
    );
}

/// P152 (e2e lanes M #5 and A1): a completed turn proves the session has started, so a leftover zero-server startup
/// seed must not keep "Starting session…" under the reply.
#[test]
fn p152_turn_end_clears_a_stale_starting_session_seed() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    app.agents.get_mut(&id).unwrap().mcp_init_progress =
        Some(crate::app::agent_view::McpInitProgress {
            total: 0,
            connected: 0,
            started_at: std::time::Instant::now(),
        });
    let _ = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    let progress = app.agents[&id].mcp_init_progress.as_ref();
    assert!(
        progress.is_none_or(|p| p.total > 0),
        "a finished turn must clear the zero-server startup seed: {progress:?}"
    );
}

/// P152: the event loop peeks the bridge status before each input batch, so a key that is handled before
/// the queued `Reconnecting` arm still cannot send; a connected status changes nothing.
#[test]
fn p152_input_after_a_started_reconnect_cannot_send() {
    use crate::acp::leader_bridge::ConnectionStatus;
    let mut app = test_app_with_agent();
    crate::app::leader_outage::hold_sends_if_reconnecting(
        &mut app,
        &ConnectionStatus::Connected { generation: 0 },
        0,
    );
    assert!(!app.reconnect_pending, "a live connection holds nothing");
    crate::app::leader_outage::hold_sends_if_reconnecting(
        &mut app,
        &ConnectionStatus::Connected { generation: 3 },
        3,
    );
    assert!(
        !app.reconnect_pending,
        "an already-handled generation holds nothing"
    );
    crate::app::leader_outage::hold_sends_if_reconnecting(
        &mut app,
        &ConnectionStatus::Connected { generation: 4 },
        3,
    );
    assert!(
        app.reconnect_pending,
        "a reconnect the loop has not handled yet (Astra r3 H1) holds sends until the re-init"
    );
    app.reconnect_pending = false;
    crate::app::leader_outage::hold_sends_if_reconnecting(
        &mut app,
        &ConnectionStatus::Reconnecting { attempt: 1 },
        0,
    );
    let effects = dispatch(
        Action::SendPrompt("typed during the outage".into()),
        &mut app,
    );
    assert!(
        effects
            .iter()
            .all(|e| !matches!(e, Effect::SendPrompt { .. })),
        "no send into the dead connection, got: {effects:?}"
    );
}

/// P152: a queued prompt the leader connection lost is answered by the bridge with a transport-loss
/// error. It never became the running turn, so the old code retired it silently; now the user is told it was not sent,
/// with its text. Other errors leave the running turn alone and say the message was not sent (W3B item 3).
#[test]
fn p152_a_lost_queued_prompt_is_reported_not_dropped() {
    fn run(error: &str) -> Vec<String> {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.session.current_prompt_id = Some("running".into());
            agent
                .shared_queue
                .push(crate::app::prompt_queue::QueueEntryWire {
                    id: "q1".into(),
                    version: 1,
                    owner: None,
                    last_editor: None,
                    kind: "prompt".into(),
                    send_as_text: false,
                    text: "queued during the outage".into(),
                    position: 0,
                    combined_texts: None,
                });
        }
        let _ = dispatch(
            Action::TaskComplete(TaskResult::PromptResponse {
                agent_id: id,
                result: Err(error.to_string()),
                http_status: None,
                verdicts: None,
                prompt_id: Some("q1".into()),
            }),
            &mut app,
        );
        assert_eq!(
            app.agents[&id].session.current_prompt_id.as_deref(),
            Some("running"),
            "the running turn is untouched"
        );
        let sb = &app.agents[&id].scrollback;
        (0..sb.len())
            .filter_map(|i| match &sb.get(i)?.block {
                RenderBlock::System(sys) => Some(sys.text.clone()),
                _ => None,
            })
            .collect()
    }
    let lost = run(&format!(
        "Internal error: {}",
        crate::acp::leader_bridge::LOST_REQUEST_ERROR_MESSAGE
    ));
    assert!(
        lost.iter()
            .any(|t| t.contains("A queued message may not have been sent")
                && t.contains("queued during the outage")),
        "the lost queued prompt is reported with its text: {lost:?}"
    );
    // The transport-loss branch is unchanged: exactly one line, none of the new wording.
    assert!(
        lost.iter()
            .all(|t| !t.contains("Your message was not sent")),
        "transport loss keeps its own wording: {lost:?}"
    );
    // W3B item 3: any other error is no longer silent. One line says it was not sent, and carries the text
    // (the queued text is not in the composer, so the line is where it stays recoverable, as in the branch above).
    let other = run("unknown session id");
    let not_sent: Vec<_> = other
        .iter()
        .filter(|t| t.contains("Your message was not sent"))
        .collect();
    assert_eq!(not_sent.len(), 1, "exactly one not-sent line: {other:?}");
    assert!(not_sent[0].contains("unknown session id"), "{other:?}");
    assert!(
        not_sent[0].contains("queued during the outage"),
        "{other:?}"
    );
    assert!(
        other.iter().all(|t| !t.contains("may not have been sent")),
        "{other:?}"
    );
}

/// Round 2 (audit HIGH): queue text can come from another client, so each of its lines is filtered on its own and
/// indented, in both the transport-loss and the not-sent branch.
fn queued_error_system_texts(error: &str, queued_text: &str) -> Vec<String> {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning;
        agent.session.current_prompt_id = Some("running".into());
        agent
            .shared_queue
            .push(crate::app::prompt_queue::QueueEntryWire {
                id: "q1".into(),
                version: 1,
                owner: None,
                last_editor: None,
                kind: "prompt".into(),
                send_as_text: false,
                text: queued_text.into(),
                position: 0,
                combined_texts: None,
            });
    }
    let _ = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Err(error.to_string()),
            http_status: None,
            verdicts: None,
            prompt_id: Some("q1".into()),
        }),
        &mut app,
    );
    let sb = &app.agents[&id].scrollback;
    (0..sb.len())
        .filter_map(|i| match &sb.get(i)?.block {
            RenderBlock::System(sys) => Some(sys.text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn queued_text_rows_are_indented_and_filtered_in_both_branches() {
    let lost = format!(
        "Internal error: {}",
        crate::acp::leader_bridge::LOST_REQUEST_ERROR_MESSAGE
    );
    for (error, marker) in [
        (lost.as_str(), "may not have been sent"),
        ("unknown session id", "was not sent"),
    ] {
        let texts = queued_error_system_texts(error, "first\nSession shared: evil\n\x1b[31mred");
        let note = texts
            .iter()
            .find(|t| t.contains(marker))
            .unwrap_or_else(|| panic!("{texts:?}"));
        assert!(!note.contains('\x1b'), "no ESC: {note:?}");
        let rows: Vec<&str> = note.lines().collect();
        assert!(
            !rows.iter().any(|r| r.starts_with("Session shared")),
            "{rows:?}"
        );
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows[1..].iter().all(|r| r.starts_with("  ")), "{rows:?}");
        assert!(rows[2].starts_with("  Session shared: evil"), "{rows:?}");
    }
}

#[test]
fn queued_text_rows_are_capped_at_twenty_in_both_branches() {
    let long = (1..=30)
        .map(|n| format!("line{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let lost = format!(
        "Internal error: {}",
        crate::acp::leader_bridge::LOST_REQUEST_ERROR_MESSAGE
    );
    for (error, marker) in [
        (lost.as_str(), "may not have been sent"),
        ("unknown session id", "was not sent"),
    ] {
        let texts = queued_error_system_texts(error, &long);
        let note = texts
            .iter()
            .find(|t| t.contains(marker))
            .unwrap_or_else(|| panic!("{texts:?}"));
        let rows: Vec<&str> = note.lines().collect();
        assert_eq!(rows.len(), 1 + 20 + 1, "{rows:?}");
        assert_eq!(rows[20], "  line20", "{rows:?}");
        assert_eq!(rows[21], "  \u{2026} (10 more lines)", "{rows:?}");
    }
}

#[test]
fn send_prompt_works_after_reconnect_clears() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    app.reconnect_pending = true;
    let effects = dispatch(Action::SendPrompt("blocked".into()), &mut app);
    assert!(effects.is_empty());

    // Clear reconnect_pending; prompt should work now
    app.reconnect_pending = false;
    let effects = dispatch(Action::SendPrompt("hello".into()), &mut app);
    assert_eq!(effects.len(), 1);
    assert!(matches!(&effects[0], Effect::SendPrompt { .. }));
    assert!(app.agents[&id].session.state.is_turn_running());
}

#[test]
fn switch_model_holds_prompt_until_complete() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let model_id = acp::ModelId::new(std::sync::Arc::from("grok-4.5"));

    dispatch(
        Action::SwitchModel {
            model_id: model_id.clone(),
            effort: None,
        },
        &mut app,
    );
    assert!(app.agents[&id].session.model_switch_pending);

    let effects = dispatch(Action::SendPrompt("hello".into()), &mut app);
    assert!(
        effects.is_empty(),
        "prompt must be queued while model switch is pending"
    );
    assert_eq!(app.agents[&id].session.queue_len(), 1);

    let effects = dispatch(
        Action::TaskComplete(TaskResult::SwitchModelComplete {
            agent_id: id,
            model_id,
            effort: None,
            result: Ok(()),
            prev_model_id: None,
        }),
        &mut app,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::SendPrompt { .. }))
    );
    assert_eq!(app.agents[&id].session.queue_len(), 0);
}

#[test]
fn slash_compact_enqueues_command() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(Action::SendPrompt("/compact".into()), &mut app);
    // /compact enqueues as Command and drains immediately (agent was idle).
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        effects.first(),
        Some(Effect::Compact {
            user_context: None,
            ..
        })
    ));
    assert!(app.agents[&id].prompt.text().is_empty());
}

#[test]
fn edit_prompt_direct_route_preserves_nonempty_draft_and_elements() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.screen_mode = crate::app::ScreenMode::Minimal;
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("existing draft");

    let effects = dispatch(Action::EditPromptExternal, &mut app);
    assert!(effects.is_empty());
    assert_eq!(app.agents[&id].prompt.text(), "existing draft");
    assert!(matches!(
        app.pending_editor,
        Some(crate::app::external_editor::PendingEditorRequest::PromptDraft {
            ref original_text,
            ..
        }) if original_text == "existing draft"
    ));
    assert!(app.agents[&id].session.pending_prompts.is_empty());

    app.pending_editor = None;
    let agent = app.agents.get_mut(&id).unwrap();
    agent.prompt.set_text("");
    agent.prompt.textarea.insert_element(
        "@src/lib.rs",
        crate::views::prompt_widget::KIND_FILE_REF,
        None,
    );
    let chip_text = agent.prompt.text().to_owned();
    let _ = dispatch(Action::EditPromptExternal, &mut app);
    assert!(app.pending_editor.is_none());
    assert_eq!(app.agents[&id].prompt.text(), chip_text);
    assert!(!app.agents[&id].prompt.textarea.elements().is_empty());
}

#[test]
fn typed_edit_prompt_command_opens_only_an_empty_draft() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.screen_mode = crate::app::ScreenMode::Minimal;
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("/edit-prompt");

    let effects = dispatch(Action::SendPrompt("/edit-prompt".into()), &mut app);
    assert!(effects.is_empty());
    assert!(app.agents[&id].prompt.text().is_empty());
    assert!(matches!(
        app.pending_editor,
        Some(crate::app::external_editor::PendingEditorRequest::PromptDraft {
            ref original_text,
            ..
        }) if original_text.is_empty()
    ));
}

#[test]
fn palette_dispatch_preserves_prompt_draft() {
    // Regression for the bug where picking a SlashCommand entry from the Ctrl-P palette wiped whatever the user had typed
    // The palette routes through Action::SendSlashCommandPreservingDraft instead of Action::SendPrompt
    // That arm calls dispatch_send_prompt_inner with clear_prompt=false
    // The slash command still resolves and emits its effect, but the textarea contents survive
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    // User has a draft typed in the prompt.
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .textarea
        .insert_str("hello");
    let initial_history_len = app.agents[&id].session.prompt_history.len();

    let effects = dispatch(
        Action::SendSlashCommandPreservingDraft("/compact".into()),
        &mut app,
    );

    // The slash command still runs end-to-end: it produces the same Compact effect that Action::SendPrompt would
    assert_eq!(effects.len(), 1);
    assert!(matches!(&effects[0], Effect::Compact { .. }));
    // But the user's draft text is intact.
    assert_eq!(app.agents[&id].prompt.text(), "hello");
    // And the slash command was not inserted into prompt history, because the user didn't type it
    assert_eq!(
        app.agents[&id].session.prompt_history.len(),
        initial_history_len,
    );
}

#[test]
fn slash_compact_with_context_enqueues_command() {
    let mut app = test_app_with_agent();
    let effects = dispatch(
        Action::SendPrompt("/compact focus on auth".into()),
        &mut app,
    );
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        effects.first(),
        Some(Effect::Compact {
            user_context: Some(ctx),
            ..
        }) if ctx == "focus on auth"
    ));
}

#[test]
fn duplicate_compact_stays_in_composer_until_the_first_finishes() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let id = AgentId(0);
    let second = "/compact keep  the plan\nand the caveats";

    dispatch(Action::SendPrompt("start a turn".into()), &mut app);
    assert!(
        dispatch(
            Action::SendPrompt("/compact keep the decisions".into()),
            &mut app,
        )
        .is_empty()
    );
    app.agents.get_mut(&id).unwrap().prompt.set_text(second);
    assert!(dispatch(Action::SendPrompt(second.into()), &mut app).is_empty());
    assert_eq!(app.agents[&id].session.queue_len(), 1);
    assert_eq!(app.agents[&id].prompt.text(), second);

    let effects = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Compact { user_context: Some(context), .. } if context == "keep the decisions"
    )));

    assert!(dispatch(Action::SendPrompt(second.into()), &mut app).is_empty());
    assert_eq!(app.agents[&id].session.queue_len(), 0);
    assert_eq!(app.agents[&id].prompt.text(), second);
    assert_eq!(
        system_lines(&app, id)
            .iter()
            .filter(|line| line.as_str() == "/compact is already queued or running.")
            .count(),
        2,
    );

    let effects = dispatch(
        Action::TaskComplete(TaskResult::CompactComplete {
            agent_id: id,
            result: Ok(()),
        }),
        &mut app,
    );
    assert!(effects.is_empty());
    let effects = dispatch(Action::SendPrompt(second.into()), &mut app);
    assert!(matches!(
        effects.as_slice(),
        [Effect::Compact { user_context: Some(context), .. }] if context == "keep  the plan\nand the caveats"
    ));
}

#[test]
fn duplicate_compact_from_a_queue_edit_keeps_the_original_row() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let command = "/compact keep the plan";
    dispatch(Action::SendPrompt("/compact".into()), &mut app);
    enqueue_local(&mut app, id, "original message");
    let local_id = app.agents[&id].session.pending_prompts[0].id;

    let effects = dispatch(
        Action::RunEditedQueuedCommand {
            local_id,
            server: None,
            text: command.into(),
        },
        &mut app,
    );

    let agent = &app.agents[&id];
    assert!(effects.is_empty());
    assert_eq!(agent.session.queue_len(), 1);
    assert_eq!(
        agent.session.pending_prompts[0].text.as_str(),
        "original message"
    );
    assert_eq!(agent.prompt.text(), command);
    assert_eq!(
        agent.toast.as_ref().map(|(message, _)| message.as_str()),
        Some("/compact is already queued or running."),
    );
}

mod unknown_slash {
    use super::*;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};

    const ID: AgentId = AgentId(0);

    #[test]
    fn runs_locally_preserves_slash_and_exit_detection() {
        use crate::app::dispatch::prompt::runs_locally;
        assert!(runs_locally(" /x"));
        assert!(runs_locally("exit"));
        assert!(!runs_locally("plain text"));
    }

    fn sync(app: &mut AppView, commands: &[acp::AvailableCommand]) {
        let agent = get_active_agent_mut(app).unwrap();
        agent
            .prompt
            .sync_acp_commands(commands, None, &agent.session.models);
    }

    fn synced() -> AppView {
        let mut app = test_app_with_agent();
        sync(&mut app, &[]);
        app
    }

    fn enter(app: &mut AppView) -> Vec<Effect> {
        let text = get_active_agent_mut(app)
            .unwrap()
            .prompt
            .try_send()
            .unwrap();
        dispatch(Action::SendPrompt(text), app)
    }

    fn hint(app: &mut AppView, text: &str) {
        let agent = get_active_agent_mut(app).unwrap();
        agent.toast = None;
        agent.prompt.set_text(text);
        agent.prompt.set_cursor(text.len());
        assert!(enter(app).is_empty());
        let agent = get_active_agent(app).unwrap();
        assert_eq!(agent.prompt.text(), text);
        assert!(agent.session.pending_prompts.is_empty());
        assert!(
            agent
                .toast
                .as_ref()
                .unwrap()
                .0
                .starts_with("Unknown command /")
        );
    }

    fn assert_sent(effects: &[Effect], expected: &str) {
        assert!(matches!(effects, [Effect::SendPrompt { text, .. }] if text.text == expected));
    }

    fn press_enter(app: &mut AppView) -> Vec<Effect> {
        app.registry = crate::actions::ActionRegistry::non_vscode_for_test();
        get_active_agent_mut(app)
            .unwrap()
            .set_active_pane(ActivePane::Prompt, true);
        let outcome = app.handle_input(&Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let crate::app::app_view::InputOutcome::Action(action) = outcome else {
            panic!("Enter must submit the composer: {outcome:?}");
        };
        dispatch(action, app)
    }

    #[test]
    fn r358_advertised_hooks_trust_submits_on_first_enter_without_completion() {
        let mut app = synced();
        sync(
            &mut app,
            &[acp::AvailableCommand::new("hooks-trust", "Trust hooks")],
        );
        let agent = get_active_agent_mut(&mut app).unwrap();
        assert!(
            !agent
                .prompt
                .slash_controller
                .registry()
                .triggers()
                .iter()
                .any(|row| row.canonical == "hooks-trust")
        );
        agent.prompt.set_text("/hooks-trust");
        assert_sent(&press_enter(&mut app), "/hooks-trust");
    }

    #[test]
    fn r358_recognition_matches_dispatch_case_and_keeps_restrictions() {
        let mut app = synced();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        let text = "/RENAME sample title";
        get_active_agent_mut(&mut app)
            .unwrap()
            .prompt
            .set_text(text);
        assert!(press_enter(&mut app).is_empty());
        assert_eq!(get_active_agent(&app).unwrap().prompt.text(), text);
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /RENAME.")
        );

        let agent = get_active_agent_mut(&mut app).unwrap();
        agent.set_restricted_commands(&["imagine".into()]);
        agent.prompt.set_text("/IMAGINE sample");
        assert!(press_enter(&mut app).is_empty());
        assert!(get_active_agent(&app).unwrap().question_view.is_some());
    }

    #[tokio::test]
    async fn r358_confirmed_text_is_literal_on_the_wire() {
        use fuigo_acp_lib::AcpAgentMessage;

        for server_queue in [false, true] {
            let mut app = synced();
            app.screen_mode = crate::app::ScreenMode::Fullscreen;
            app.leader_mode = server_queue;
            let text = "/hooks-trust";
            if server_queue {
                get_active_agent_mut(&mut app)
                    .unwrap()
                    .adopt_running_prompt("running".into());
            }
            get_active_agent_mut(&mut app)
                .unwrap()
                .prompt
                .set_text(text);
            assert!(press_enter(&mut app).is_empty());
            assert!(
                agent_toast(&app)
                    .unwrap()
                    .starts_with("Unknown command /hooks-trust.")
            );
            let mut effects = press_enter(&mut app);
            assert_eq!(effects.len(), 1);
            let AcpAgentMessage::Prompt(args) = request_from_effect(effects.remove(0)).await else {
                panic!("expected ACP prompt");
            };
            let [acp::ContentBlock::Text(block)] = args.request.prompt.as_slice() else {
                panic!("expected a text prompt");
            };
            assert_eq!(block.text, text);
            assert_eq!(
                block.meta.as_ref().and_then(|meta| meta.get("sendAsText")),
                Some(&serde_json::Value::Bool(true))
            );
        }
    }

    async fn request_from_effect(effect: Effect) -> fuigo_acp_lib::AcpAgentMessage {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (progress_tx, _progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = tokio::task::JoinSet::new();
        crate::app::effects::execute(
            effect,
            &mut tasks,
            &tx,
            std::path::Path::new("."),
            &crate::app::effects::SessionFlags::default(),
            &progress_tx,
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .expect("expected an ACP request")
    }

    #[tokio::test]
    async fn r360_unchanged_queued_edit_is_sent_now_as_text() {
        use crate::app::app_view::InputOutcome;

        let mut app = synced();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        app.leader_mode = false;
        let agent = get_active_agent_mut(&mut app).unwrap();
        agent.adopt_running_prompt("running".into());
        agent.prompt.set_text("/hooks-trust");
        assert!(press_enter(&mut app).is_empty());
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /hooks-trust.")
        );
        assert!(press_enter(&mut app).is_empty());

        let agent = get_active_agent_mut(&mut app).unwrap();
        let [row] = agent.session.pending_prompts.make_contiguous() else {
            panic!("expected a local queued row");
        };
        let row_id = row.id;
        agent.sync_queue_pane();
        agent.set_active_pane(ActivePane::Queue, true);
        agent.queue.list_state.select_by_id(row_id);
        app.handle_input(&Event::Key(KeyEvent::new(
            KeyCode::Char('e'),
            KeyModifiers::NONE,
        )));
        assert!(matches!(
            get_active_agent(&app).unwrap().prompt_mode,
            crate::app::agent_view::PromptMode::EditingQueued { .. }
        ));

        let InputOutcome::Action(action) = app.handle_input(&Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::CONTROL,
        ))) else {
            panic!("Ctrl+Enter must interject the edited row");
        };
        let [effect] = dispatch(action, &mut app).try_into().ok().unwrap();
        let fuigo_acp_lib::AcpAgentMessage::Prompt(args) = request_from_effect(effect).await else {
            panic!("expected an ACP prompt");
        };
        let params = serde_json::to_value(&args.request).unwrap();
        assert_eq!(params["_meta"]["sendNow"], true);
        assert_eq!(params["prompt"][0]["text"], "/hooks-trust");
        assert_eq!(params["prompt"][0]["_meta"]["sendAsText"], true);
    }

    #[test]
    fn r360_confirmed_prompt_keeps_literal_intent_while_image_persists() {
        if crate::test_util::rerun_without_ambient_ssh() {
            return;
        }
        let mut app = synced();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 0, 0, 255]))
            .save(&path)
            .unwrap();
        let agent = get_active_agent_mut(&mut app).unwrap();
        agent.session.cwd = dir.path().to_path_buf();
        agent.set_active_pane(ActivePane::Prompt, true);
        agent.prompt.set_text("/r360-workflow ");
        agent.prompt.set_cursor(agent.prompt.text().len());
        agent.handle_input(
            &Event::Paste(path.display().to_string()),
            &crate::actions::ActionRegistry::defaults(),
        );
        let (agent_id, mut image, images_dir) = std::mem::take(&mut agent.pending_effects)
            .into_iter()
            .find_map(|effect| match effect {
                Effect::PersistPromptImage {
                    agent_id,
                    image,
                    images_dir,
                } => Some((agent_id, image, images_dir)),
                _ => None,
            })
            .expect("the image must be waiting for persistence");

        assert!(press_enter(&mut app).is_empty());
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /r360-workflow.")
        );
        assert!(press_enter(&mut app).is_empty());
        assert!(app.agents[&ID].deferred_send.is_some());

        sync(
            &mut app,
            &[acp::AvailableCommand::new("r360-workflow", "Run workflow")],
        );
        crate::prompt_images::persist_to_session(&mut image, &images_dir).unwrap();
        let effects = dispatch(
            Action::TaskComplete(TaskResult::PromptImagePersisted { agent_id, image }),
            &mut app,
        );
        std::fs::remove_dir_all(images_dir).unwrap();
        let [Effect::SendPromptBlocks { blocks, .. }] = effects.as_slice() else {
            panic!("expected automatic prompt delivery, got {effects:?}");
        };
        assert!(matches!(
            blocks.as_slice(),
            [acp::ContentBlock::Text(text), acp::ContentBlock::Image(_)]
                if text.text.trim() == "/r360-workflow [Image #1]"
        ));
        assert!(fuigo_shell::extensions::prompt_meta::send_as_text(blocks));
    }

    #[test]
    fn r364_edited_deferred_literal_prompt_requires_confirmation() {
        if crate::test_util::rerun_without_ambient_ssh() {
            return;
        }
        let mut app = synced();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([1, 0, 0, 255]))
            .save(&path)
            .unwrap();
        let agent = get_active_agent_mut(&mut app).unwrap();
        agent.session.cwd = dir.path().to_path_buf();
        agent.set_active_pane(ActivePane::Prompt, true);
        agent.prompt.set_text("/unknown ");
        agent.prompt.set_cursor(agent.prompt.text().len());
        agent.handle_input(
            &Event::Paste(path.display().to_string()),
            &crate::actions::ActionRegistry::defaults(),
        );
        let (agent_id, mut image, images_dir) = std::mem::take(&mut agent.pending_effects)
            .into_iter()
            .find_map(|effect| match effect {
                Effect::PersistPromptImage {
                    agent_id,
                    image,
                    images_dir,
                } => Some((agent_id, image, images_dir)),
                _ => None,
            })
            .expect("the image must be waiting for persistence");

        assert!(press_enter(&mut app).is_empty());
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /unknown.")
        );
        assert!(press_enter(&mut app).is_empty());
        assert!(matches!(
            &app.agents[&ID].deferred_send,
            Some(crate::app::agent_view::AgentDeferredSend::SendPrompt(prompt))
                if prompt.is_literal() && prompt.text.trim_end() == "/unknown [Image #1]"
        ));

        app.handle_input(&Event::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )));
        let agent = get_active_agent_mut(&mut app).unwrap();
        let edited = "/unknown [Image #1] x";
        assert_eq!(agent.prompt.text(), edited);
        agent.toast = None;

        crate::prompt_images::persist_to_session(&mut image, &images_dir).unwrap();
        let effects = dispatch(
            Action::TaskComplete(TaskResult::PromptImagePersisted { agent_id, image }),
            &mut app,
        );
        std::fs::remove_dir_all(images_dir).unwrap();
        assert!(
            effects.is_empty(),
            "the edited draft was sent before reconfirmation"
        );
        let agent = &app.agents[&ID];
        assert_eq!(agent.prompt.text(), edited);
        assert!(agent.session.pending_prompts.is_empty());
        let toast = agent_toast(&app).unwrap();
        assert!(toast.starts_with("Unknown command /unknown."));
        assert!(toast.ends_with("Press Enter again to send it as text."));
    }

    #[tokio::test]
    async fn r360_escape_clear_disarms_the_draft() {
        use crate::app::app_view::InputOutcome;

        let mut app = synced();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        let text = "/hooks-trust";
        get_active_agent_mut(&mut app)
            .unwrap()
            .prompt
            .set_text(text);
        assert!(press_enter(&mut app).is_empty());
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /hooks-trust.")
        );

        let esc = Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.handle_input(&esc), InputOutcome::Changed));
        let InputOutcome::Action(action @ Action::ClearPrompt) = app.handle_input(&esc) else {
            panic!("Esc Esc must clear the draft");
        };
        assert!(dispatch(action, &mut app).is_empty());
        assert!(get_active_agent(&app).unwrap().prompt.text().is_empty());

        get_active_agent_mut(&mut app).unwrap().toast = None;
        for ch in text.chars() {
            app.handle_input(&Event::Key(KeyEvent::new(
                KeyCode::Char(ch),
                KeyModifiers::NONE,
            )));
        }
        assert!(press_enter(&mut app).is_empty());
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /hooks-trust.")
        );
        let [effect] = press_enter(&mut app).try_into().ok().unwrap();
        let fuigo_acp_lib::AcpAgentMessage::Prompt(args) = request_from_effect(effect).await else {
            panic!("expected an ACP prompt");
        };
        let [acp::ContentBlock::Text(block)] = args.request.prompt.as_slice() else {
            panic!("expected a text block");
        };
        assert_eq!(block.text, text);
        assert_eq!(
            block.meta.as_ref().and_then(|meta| meta.get("sendAsText")),
            Some(&serde_json::Value::Bool(true))
        );
    }

    #[test]
    fn suggests_top_visible_match_without_submitting() {
        let mut app = test_app_with_agent();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        sync(&mut app, &[acp::AvailableCommand::new("commit", "Commit")]);
        hint(&mut app, "/comit");
        assert_eq!(
            agent_toast(&app).unwrap(),
            "Unknown command /comit. Did you mean /commit? Press Enter again to send it as text."
        );
    }

    #[test]
    fn minimal_omits_invisible_match_and_uses_scrollback() {
        let mut app = synced();
        app.screen_mode = crate::app::ScreenMode::Minimal;
        let agent = app.agents.get_mut(&ID).unwrap();
        agent.prompt.set_screen_mode(app.screen_mode);
        agent.set_dashboard_visible(true);
        agent.prompt.set_text("/dashboar");
        assert!(enter(&mut app).is_empty());
        assert!(agent_toast(&app).is_none());
        assert_eq!(
            last_system_text(&app, ID),
            "Unknown command /dashboar. Press Enter again to send it as text."
        );
    }

    #[test]
    fn second_enter_sends_original_text_once() {
        let mut app = synced();
        hint(&mut app, "/comit  message");
        assert_sent(&enter(&mut app), "/comit  message");
        assert!(app.agents[&ID].prompt.text().is_empty());
        hint(&mut app, "/comit  message");
    }

    #[test]
    fn edit_requires_a_fresh_hint() {
        let mut app = synced();
        hint(&mut app, "/comit");
        hint(&mut app, "/comit edited");
    }

    #[test]
    fn paste_requires_a_fresh_hint() {
        let mut app = synced();
        hint(&mut app, "/comit");
        let agent = app.agents.get_mut(&ID).unwrap();
        agent.set_active_pane(ActivePane::Prompt, true);
        agent.handle_input(
            &crossterm::event::Event::Paste(" more".into()),
            &app.registry,
        );
        assert_eq!(agent.prompt.text(), "/comit more");
        agent.toast = None;
        assert!(enter(&mut app).is_empty());
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /comit.")
        );
    }

    #[test]
    fn same_text_on_another_tab_needs_its_own_hint() {
        let mut app = test_app_with_two_agents();
        sync(&mut app, &[]);
        hint(&mut app, "/comit");
        switch_to_agent(&mut app, AgentId(1), SwitchCause::Picker);
        sync(&mut app, &[]);
        hint(&mut app, "/comit");
        switch_to_agent(&mut app, ID, SwitchCause::Picker);
        assert!(enter(&mut app).is_empty());
        assert_eq!(get_active_agent(&app).unwrap().prompt.text(), "/comit");
    }

    #[test]
    fn catalog_update_disarms_confirmation_and_dispatches_the_advertised_command() {
        let mut app = synced();
        hint(&mut app, "/comit  message");
        sync(
            &mut app,
            &[acp::AvailableCommand::new("comit", "Late command")],
        );
        // ACP dispatch normalizes spacing after a recognized command.
        assert_sent(&enter(&mut app), "/comit message");
    }

    #[test]
    fn first_catalog_even_if_empty_enables_hints() {
        let mut app = test_app_with_agent();
        assert_sent(&dispatch_send_prompt(&mut app, "/comit".into()), "/comit");
        sync(&mut app, &[]);
        hint(&mut app, "/comit");
    }

    #[test]
    fn path_and_non_command_tokens_pass_through() {
        for text in ["/tmp/x.log shows a panic", "/foo.bar", "/café", "/"] {
            let mut app = synced();
            assert_sent(&dispatch_send_prompt(&mut app, text.into()), text);
        }
        hint(&mut synced(), " /plugin:wrong_name-2 arg");
    }

    #[test]
    fn late_acp_name_dispatches_normally() {
        let mut app = synced();
        sync(
            &mut app,
            &[acp::AvailableCommand::new("comit", "Late command")],
        );
        assert_sent(
            &dispatch_send_prompt(&mut app, "/comit  message".into()),
            "/comit message",
        );
        hint(&mut app, "/comitt");
    }

    #[test]
    fn hidden_names_and_aliases_keep_their_dispatch_behavior() {
        for text in ["/dashboard", "/agents-dashboard"] {
            let mut app = synced();
            app.agents
                .get_mut(&ID)
                .unwrap()
                .set_dashboard_visible(false);
            assert_sent(&dispatch_send_prompt(&mut app, text.into()), text);
            hint(&mut app, "/dashboar");
        }
    }

    #[test]
    fn restricted_command_still_opens_the_notice() {
        let mut app = synced();
        app.agents
            .get_mut(&ID)
            .unwrap()
            .set_restricted_commands(&["imagine".into()]);
        hint(&mut app, "/imagne");
        assert!(dispatch_send_prompt(&mut app, "/imagine".into()).is_empty());
        assert!(app.agents[&ID].question_view.is_some());
    }

    #[test]
    fn streaming_dictation_edit_requires_confirmation_of_the_combined_prompt() {
        use crate::app::app_view::{VoiceState, VoiceTarget};

        let mut app = synced();
        app.screen_mode = crate::app::ScreenMode::Fullscreen;
        hint(&mut app, "/comit");
        app.voice_config.stt_mode = fuigo_voice::SttMode::Streaming;
        app.voice_state = VoiceState::Recording {
            session: 1,
            hold: false,
            target: VoiceTarget::Agent(ID),
            interim: Some("this file".into()),
            submit_snapshot: None,
        };

        assert!(press_enter(&mut app).is_empty());
        assert_eq!(app.agents[&ID].prompt.text(), "/comit this file");
        assert!(
            agent_toast(&app)
                .unwrap()
                .starts_with("Unknown command /comit.")
        );
        let effects = press_enter(&mut app);
        assert!(matches!(
            effects.as_slice(),
            [Effect::SendPrompt { text, .. }] if text.as_str() == "/comit this file" && text.is_literal()
        ));
    }

    #[test]
    fn follow_up_sends_literally_and_disarms_the_draft() {
        let mut app = synced();
        hint(&mut app, "/comit");
        let effects = dispatch(Action::SubmitFollowUp("/comit".into()), &mut app);
        assert!(matches!(
            effects.as_slice(),
            [Effect::SendPrompt { text, .. }] if text.as_str() == "/comit" && text.is_literal()
        ));
        assert_eq!(app.agents[&ID].prompt.text(), "/comit");
        hint(&mut app, "/comit");
    }

    #[test]
    fn edited_queue_row_runs_and_disarms_the_draft() {
        let mut app = synced();
        hint(&mut app, "/comit");
        enqueue_local(&mut app, ID, "old row");
        let local_id = app.agents[&ID].session.pending_prompts[0].id;
        let effects = dispatch(
            Action::RunEditedQueuedCommand {
                local_id,
                server: None,
                text: "/compact".into(),
            },
            &mut app,
        );
        assert!(matches!(effects.as_slice(), [Effect::Compact { .. }]));
        assert_eq!(app.agents[&ID].prompt.text(), "/comit");
        hint(&mut app, "/comit");
    }
}

#[test]
fn slash_unknown_command_passthrough_enqueues_prompt() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(Action::SendPrompt("/unknown-cmd arg1".into()), &mut app);
    // An unknown slash command passes through and is enqueued as a prompt
    assert_eq!(effects.len(), 1);
    assert!(
        matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "/unknown-cmd arg1")
    );
    assert!(app.agents[&id].prompt.text().is_empty());
}

#[test]
fn non_slash_prompt_still_works() {
    // Verify normal prompts are unaffected by the slash dispatch rewrite.
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(Action::SendPrompt("hello world".into()), &mut app);
    assert_eq!(effects.len(), 1);
    assert!(matches!(&effects[0], Effect::SendPrompt { text, .. } if text.text == "hello world"));
    assert!(app.agents[&id].prompt.text().is_empty());
}

#[test]
fn submit_question_answers_cancel_clears_local_modal_and_restores_prompt() {
    // Full-stack contract test: cancel through the public `submit_question_answers` entry point must
    //   (a) take and drop the local question_view
    //   (b) restore the stashed prompt text and cursor
    //   (c) return InputOutcome::Changed (no Action)
    // and silently drop the directive carried by LocalQuestionKind::Fork.
    // This complements the inner `translate_local_submit_*` tests
    // It exercises the prompt.restore and cleanup_question_state contract that lives in `submit_question_answers` itself
    use crate::views::question_view::{LocalQuestionKind, QuestionViewState};
    use fuigo_tools::implementations::fuigo_build::ask_user_question::{Question, QuestionOption};

    let mut app = fork_test_app();
    let id = AgentId(0);

    // Plant text in the prompt that should be restored on cancel.
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("user typed text");
    let stashed = app.agents.get_mut(&id).unwrap().prompt.stash();

    let q = Question {
        question: "fork worktree?".into(),
        options: (0..2)
            .map(|_| QuestionOption {
                label: "opt".into(),
                description: String::new(),
                preview: None,
                id: None,
            })
            .collect(),
        multi_select: Some(false),
        id: None,
    };
    app.agents.get_mut(&id).unwrap().question_view = Some(
        QuestionViewState::new("local-fork".into(), vec![q], stashed).with_local_kind(
            LocalQuestionKind::Fork {
                directive: Some("dropped-on-cancel".into()),
                at_turn: None,
            },
        ),
    );

    // Cancel through the production submit path (skipped == true).
    let outcome = app
        .agents
        .get_mut(&id)
        .unwrap()
        .submit_question_answers_for_test(true);

    assert!(
        matches!(outcome, crate::app::app_view::InputOutcome::Changed),
        "cancel must return Changed, got {outcome:?}"
    );
    assert!(
        app.agents[&id].question_view.is_none(),
        "question_view must be cleared after cancel"
    );
    assert_eq!(
        app.agents[&id].prompt.text(),
        "user typed text",
        "prompt text must be restored from stash"
    );
}

#[test]
fn entry_title_prefers_generated_summary_over_first_prompt() {
    use crate::scrollback::block::RenderBlock;
    use crate::views::session_title::entry_title;
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.generated_session_title = Some("LLM short title".into());
    agent
        .scrollback
        .push_block(RenderBlock::user_prompt("longer first user prompt text"));
    let title = entry_title(&app.agents[&AgentId(0)]);
    assert_eq!(title, "LLM short title");
}

#[test]
fn entry_title_falls_back_to_first_user_prompt() {
    use crate::scrollback::block::RenderBlock;
    use crate::views::session_title::entry_title;
    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent
        .scrollback
        .push_block(RenderBlock::user_prompt("first message in this agent"));
    let title = entry_title(&app.agents[&AgentId(0)]);
    assert_eq!(title, "first message in this agent");
}

#[test]
fn prompt_history_loaded_refreshes_open_history_search_with_current_query() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.prompt_history = vec!["first prompt".into(), "second prompt".into()];
        let history = agent.combined_prompt_history();
        assert!(agent.prompt.history_search.activate(&history, ""));
        // Wait on the matcher's answers themselves, not on a fixed number of polls (P78: a loaded host does not schedule the matcher thread inside 100 ms).
        // The opening list first: the snapshot before any answer is empty too, so "no results" would otherwise be true before the query was ever matched.
        agent
            .prompt
            .history_search
            .poll_until("the opening list", |s| s.result_count() == 2);
        agent.prompt.set_text("third");
        agent.prompt.history_search.update_query("third");
        agent
            .prompt
            .history_search
            .poll_until("no match for a query no entry contains", |s| {
                s.result_count() == 0
            });
    }

    dispatch(
        Action::TaskComplete(TaskResult::PromptHistoryLoaded {
            agent_id: id,
            prompts: vec![
                "first prompt".into(),
                "second prompt".into(),
                "third prompt".into(),
            ],
        }),
        &mut app,
    );

    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .prompt
        .history_search
        .poll_until("the refreshed history under the preserved query", |s| {
            s.result_count() == 1 && s.selected_text() == Some("third prompt")
        });
    assert_eq!(agent.prompt.history_search.selected, 0);
    assert!(!agent.session.prompt_history_loading);

    agent.prompt.history_search.deactivate();
}

/// Image paths pasted one after another attach at once, while every write into the session directory is still held.
/// The write fsyncs: run on the event loop it froze the composer, and the next paste, for as long as the disk took.
#[test]
fn pasted_image_paths_attach_while_the_session_write_is_held() {
    use crossterm::event::Event;
    if crate::test_util::rerun_without_ambient_ssh() {
        return;
    }
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let dir = tempfile::tempdir().unwrap();
    let registry = crate::actions::ActionRegistry::defaults();
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.cwd = dir.path().to_path_buf();
    agent.set_active_pane(ActivePane::Prompt, true);
    let images_dir = crate::prompt_images::session_images_dir(
        agent.session.session_id.as_ref(),
        &agent.session.cwd,
    )
    .expect("the session is bound");

    for n in 1..=3u8 {
        let path = dir.path().join(format!("img_{n}.png"));
        image::RgbaImage::from_pixel(32, 32, image::Rgba([n, 0, 0, 255]))
            .save(&path)
            .unwrap();
        agent.handle_input(&Event::Paste(path.display().to_string()), &registry);
        assert!(agent.prompt.text().contains(&format!("[Image #{n}]")));
    }
    assert!(
        !images_dir.exists(),
        "the paste handler wrote to the session directory on the event loop"
    );
    let expected: Vec<_> = agent
        .prompt
        .images
        .iter()
        .map(|image| crate::prompt_images::load_for_send(image).expect("sendable while held"))
        .collect();

    // Enter before the writes land: the send waits and keeps the draft
    let held = std::mem::take(&mut agent.pending_effects);
    let text = agent.prompt.text().to_owned();
    assert!(dispatch(Action::SendPrompt(text), &mut app).is_empty());
    assert_eq!(app.agents[&id].prompt.images.len(), 3);

    // Release the held writes; the last one releases the send
    let mut sent = Vec::new();
    for effect in held {
        if let Effect::PersistPromptImage {
            agent_id,
            mut image,
            images_dir,
        } = effect
        {
            assert!(sent.is_empty(), "sent before every write landed");
            crate::prompt_images::persist_to_session(&mut image, &images_dir).unwrap();
            sent = dispatch(
                Action::TaskComplete(TaskResult::PromptImagePersisted { agent_id, image }),
                &mut app,
            );
        }
    }
    let blocks = sent
        .iter()
        .find_map(|effect| match effect {
            Effect::SendPromptBlocks { blocks, .. } => Some(blocks),
            _ => None,
        })
        .expect("the held send goes out");
    let sent_images: Vec<_> = blocks
        .iter()
        .filter_map(|block| match block {
            acp::ContentBlock::Image(image) => Some(image),
            _ => None,
        })
        .collect();
    assert_eq!(sent_images.len(), 3);
    for (image, (bytes, _)) in sent_images.into_iter().zip(expected) {
        use base64::Engine as _;
        assert_eq!(
            image.data,
            base64::engine::general_purpose::STANDARD.encode(bytes)
        );
        let uri = image.uri.as_deref().expect("a session uri");
        assert!(
            uri.starts_with(&format!("file://{}", images_dir.display())),
            "the message must name the session copy, got {uri}"
        );
    }
    let _ = std::fs::remove_dir_all(images_dir.parent().unwrap());
}

/// An image whose copy is not in the folder of the session the prompt goes to (saved under another session, as a
/// paste made before a worktree session replaced the one it was pasted in) is copied there when the prompt is sent,
/// so the sent block names this session's copy (the prompt's thumbnail is drawn from it).
#[test]
fn a_sent_image_saved_under_another_session_is_copied_into_this_one() {
    use crossterm::event::Event;
    if crate::test_util::rerun_without_ambient_ssh() {
        return;
    }
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let registry = crate::actions::ActionRegistry::defaults();
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.cwd = dir.path().to_path_buf();
    agent.set_active_pane(ActivePane::Prompt, true);
    let images_dir = crate::prompt_images::session_images_dir(
        agent.session.session_id.as_ref(),
        &agent.session.cwd,
    )
    .expect("the session is bound");
    let path = dir.path().join("img.png");
    image::RgbaImage::from_pixel(32, 32, image::Rgba([9, 0, 0, 255]))
        .save(&path)
        .unwrap();
    agent.handle_input(&Event::Paste(path.display().to_string()), &registry);
    let (agent_id, mut image) = std::mem::take(&mut agent.pending_effects)
        .into_iter()
        .find_map(|effect| match effect {
            Effect::PersistPromptImage {
                agent_id, image, ..
            } => Some((agent_id, image)),
            _ => None,
        })
        .expect("the image waits for its write");
    crate::prompt_images::persist_to_session(&mut image, elsewhere.path()).unwrap();
    dispatch(
        Action::TaskComplete(TaskResult::PromptImagePersisted { agent_id, image }),
        &mut app,
    );
    let text = app.agents[&id].prompt.text().to_owned();
    let sent = dispatch(Action::SendPrompt(text), &mut app);
    let blocks = sent
        .iter()
        .find_map(|effect| match effect {
            Effect::SendPromptBlocks { blocks, .. } => Some(blocks),
            _ => None,
        })
        .expect("the prompt goes out");
    let uri = blocks
        .iter()
        .find_map(|block| match block {
            acp::ContentBlock::Image(image) => image.uri.clone(),
            _ => None,
        })
        .expect("an image uri");
    let copy = uri.strip_prefix("file://").expect("a file uri");
    assert_eq!(
        std::path::Path::new(copy).parent(),
        Some(images_dir.as_path()),
        "the message must name this session's copy, got {uri}"
    );
    assert!(std::path::Path::new(copy).is_file());
    let _ = std::fs::remove_dir_all(images_dir.parent().unwrap());
}

/// Paste-then-immediate-send race (agent prompt): Enter fires before the deferred probe completes and the Cmd+V'd image must not be dropped.
/// The send is stashed while the probe is in flight and re-issued on completion, so the sent content carries the image.
#[test]
fn agent_send_before_paste_probe_keeps_image() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.set_active_pane(ActivePane::Prompt, true);
        agent.prompt.set_text("look at this");
    }
    // Cmd+V an image: the probe defers (raster snapshot present)
    crate::clipboard::set_clipboard_probe_hook(crate::clipboard::ClipboardProbeHook::with_raster(
        None,
    ));
    {
        let agent = app.agents.get_mut(&id).unwrap();
        let _ = agent
            .handle_prompt_key_for_test(&KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
    }
    let ctx = app.agents[&id]
        .pending_effects
        .iter()
        .find_map(|e| match e {
            Effect::ProbeClipboardAttachment { ctx, .. } => Some(ctx.clone()),
            _ => None,
        })
        .expect("Cmd+V of an image must defer a probe");
    crate::clipboard::clear_clipboard_probe_hook();
    assert_eq!(app.agents[&id].paste_probe_in_flight, 1);

    // Enter before the probe completes: the send is stashed (no enqueue)
    let effects = dispatch(Action::SendPrompt("look at this".into()), &mut app);
    assert!(
        effects.is_empty(),
        "the send must be stashed while the probe is in flight"
    );
    assert!(app.agents[&id].deferred_send.is_some());
    assert!(
        app.agents[&id].session.pending_prompts.is_empty(),
        "nothing enqueued before the image attaches"
    );

    // The probe completes with the image: attach it AND re-issue the stashed send, which now carries the image content block
    let pasted = crate::prompt_images::from_clipboard_data(&crate::clipboard::ImageData {
        data: vec![1, 2, 3],
        mime_type: "image/png".into(),
    });
    let effects = dispatch(
        Action::TaskComplete(TaskResult::ClipboardAttachmentProbed {
            ctx,
            image: crate::app::actions::ProbedAttachment::Image(pasted),
            file_urls: None,
        }),
        &mut app,
    );
    assert_eq!(app.agents[&id].paste_probe_in_flight, 0);
    assert!(
        app.agents[&id].deferred_send.is_none(),
        "the stashed send was consumed"
    );
    let sent_image = effects.iter().any(|e| {
        matches!(
            e,
            Effect::SendPromptBlocks { blocks, .. }
                if blocks.iter().any(|b| matches!(b, acp::ContentBlock::Image(_)))
        )
    });
    assert!(
        sent_image,
        "the re-issued send must carry the pasted image; effects = {effects:?}"
    );
}

/// Paste-then-immediate-interject race: Ctrl+Enter while the pasted image's probe is still off-thread must stash the interject (draft untouched).
/// It is re-issued on completion carrying the freshly attached image, mirroring the Enter/SendPrompt stash.
#[test]
fn interject_before_paste_probe_keeps_image() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.state = AgentState::TurnRunning; // interject needs a live turn
        agent.set_active_pane(ActivePane::Prompt, true);
        agent.prompt.set_text("look at this");
    }
    // Cmd+V an image: the probe defers
    crate::clipboard::set_clipboard_probe_hook(crate::clipboard::ClipboardProbeHook::with_raster(
        None,
    ));
    {
        let agent = app.agents.get_mut(&id).unwrap();
        let _ = agent
            .handle_prompt_key_for_test(&KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
    }
    let ctx = app.agents[&id]
        .pending_effects
        .iter()
        .find_map(|e| match e {
            Effect::ProbeClipboardAttachment { ctx, .. } => Some(ctx.clone()),
            _ => None,
        })
        .expect("Cmd+V of an image must defer a probe");
    crate::clipboard::clear_clipboard_probe_hook();

    // Ctrl+Enter before the probe completes: stashed, draft untouched
    {
        let agent = app.agents.get_mut(&id).unwrap();
        let outcome =
            agent.handle_prompt_key_for_test(&KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL));
        assert!(
            matches!(outcome, crate::app::app_view::InputOutcome::Changed),
            "the interject must be stashed, not emitted, got {outcome:?}"
        );
    }
    assert_eq!(
        app.agents[&id].deferred_send,
        Some(crate::app::agent_view::AgentDeferredSend::Interject)
    );
    assert_eq!(
        app.agents[&id].prompt.text(),
        "look at this",
        "the stash must not consume the draft before the image attaches"
    );

    // The probe completes with the image: attach it AND re-issue the interject, which now carries the image content block
    let pasted = crate::prompt_images::from_clipboard_data(&crate::clipboard::ImageData {
        data: vec![1, 2, 3],
        mime_type: "image/png".into(),
    });
    let effects = dispatch(
        Action::TaskComplete(TaskResult::ClipboardAttachmentProbed {
            ctx,
            image: crate::app::actions::ProbedAttachment::Image(pasted),
            file_urls: None,
        }),
        &mut app,
    );
    assert_eq!(app.agents[&id].paste_probe_in_flight, 0);
    assert!(app.agents[&id].deferred_send.is_none());
    let sent_image = effects.iter().any(|e| {
        matches!(
            e,
            Effect::SendPromptNow { blocks, .. }
                if blocks.iter().any(|b| matches!(b, acp::ContentBlock::Image(_)))
        )
    });
    assert!(
        sent_image,
        "the re-issued send-now must carry the pasted image; effects = {effects:?}"
    );
    assert_eq!(
        app.agents[&id].prompt.text(),
        "",
        "the reissue consumes the draft exactly like a direct interject"
    );
    assert!(app.agents[&id].prompt.images.is_empty());
}

/// Guard: a stashed send must NOT be re-issued to the wrong session when the user switched agents during the probe window.
/// The image still attaches to the original target; the stale send is dropped, not sent to the new agent.
#[test]
fn agent_paste_completion_after_switch_does_not_send_to_other_agent() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent(); // agent A = AgentId(0), active view
    let a = AgentId(0);
    let b = AgentId(1);
    // A second agent B for the user to switch to mid-probe.
    let session_b = make_test_agent_session(&app, b, "session-b");
    app.agents
        .insert(b, AgentView::new(session_b, ScrollbackState::new()));

    // Cmd+V an image into A (active view A): the probe defers
    {
        let agent = app.agents.get_mut(&a).unwrap();
        agent.set_active_pane(ActivePane::Prompt, true);
        agent.prompt.set_text("for agent A");
    }
    crate::clipboard::set_clipboard_probe_hook(crate::clipboard::ClipboardProbeHook::with_raster(
        None,
    ));
    {
        let agent = app.agents.get_mut(&a).unwrap();
        let _ = agent
            .handle_prompt_key_for_test(&KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
    }
    let ctx = app.agents[&a]
        .pending_effects
        .iter()
        .find_map(|e| match e {
            Effect::ProbeClipboardAttachment { ctx, .. } => Some(ctx.clone()),
            _ => None,
        })
        .expect("Cmd+V of an image must defer a probe");
    crate::clipboard::clear_clipboard_probe_hook();
    // Model the event loop: `AppView::handle_input` drains the view's pending effects after the key event, before the completion arrives
    // The completion arm hands back anything still queued
    app.agents.get_mut(&a).unwrap().pending_effects.clear();

    // Enter (still on A): the send is stashed
    let effects = dispatch(Action::SendPrompt("for agent A".into()), &mut app);
    assert!(effects.is_empty());
    assert!(app.agents[&a].deferred_send.is_some());

    // User switches to agent B during the probe window.
    app.active_view = ActiveView::Agent(b);
    let b_queue_before = app.agents[&b].session.pending_prompts.len();

    // A's probe completes.
    let pasted = crate::prompt_images::from_clipboard_data(&crate::clipboard::ImageData {
        data: vec![1, 2, 3],
        mime_type: "image/png".into(),
    });
    let effects = dispatch(
        Action::TaskComplete(TaskResult::ClipboardAttachmentProbed {
            ctx,
            image: crate::app::actions::ProbedAttachment::Image(pasted),
            file_urls: None,
        }),
        &mut app,
    );

    // (1) The image attaches to the ORIGINAL target A.
    assert_eq!(app.agents[&a].prompt.images.len(), 1);
    assert!(app.agents[&a].prompt.text().contains("[Image #1]"));
    let preview_identity = app.agents[&a].prompt.images[0].preview.identity();
    // (2) A's stash is cleared so it can't leak.
    assert!(app.agents[&a].deferred_send.is_none());
    assert_eq!(app.agents[&a].paste_probe_in_flight, 0);
    // (3) No send is re-issued to the now-active B
    // The only returned effect prepares the image that was attached to A
    match effects.as_slice() {
        [Effect::PreparePromptImagePreview { preparation }] => assert_eq!(
            preparation.preview().identity(),
            preview_identity,
            "preview preparation must belong to agent A's attached image",
        ),
        other => panic!("expected only agent A preview preparation, got {other:?}"),
    }
    assert_eq!(
        app.agents[&b].session.pending_prompts.len(),
        b_queue_before,
        "agent B's queue must be untouched"
    );
}

/// A prompt submitted before the session binds is held in the agent's queue rather than dropped.
/// `maybe_drain_queue` emits nothing until `SessionCreated` arrives.
#[test]
fn prompt_before_the_session_binds_is_queued() {
    let mut app = test_app();
    dispatch(Action::NewSession, &mut app);
    let id = AgentId(0);
    assert!(
        app.agents[&id].session.session_id.is_none(),
        "precondition: session not bound yet"
    );

    let effects = dispatch_send_prompt_inner(&mut app, "fix the bug".into(), true, false);

    assert_eq!(
        app.agents[&id].session.queue_len(),
        1,
        "the prompt must be queued, not dropped"
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::SendPrompt { .. })),
        "nothing may go to the wire before the session binds, got {effects:?}"
    );
}

// ── Screen-mode slash gate tests ────────────────────────────────────

/// Returns true if any system block in agent 0's scrollback contains `needle`.
/// Avoids `last_system_text`'s "last block must be System" panic for the allowed-command control (which may leave no system block).
fn scrollback_has_system_text(app: &AppView, id: AgentId, needle: &str) -> bool {
    let sb = &app.agents[&id].scrollback;
    (0..sb.len()).any(
        |i| matches!(&sb.get(i).unwrap().block, RenderBlock::System(s) if s.text.contains(needle)),
    )
}

#[test]
fn minimal_mode_blocks_fullscreen_pane_slash_command() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let before = agent_scrollback_len(&app);
    // `/find` drives the deleted interactive scrollback pane.
    let effects = dispatch_send_prompt(&mut app, "/find foo".into());
    assert!(
        effects.is_empty(),
        "a gated command must not produce effects, got: {effects:?}"
    );
    assert_eq!(
        agent_scrollback_len(&app),
        before + 1,
        "the gate should commit exactly one system block"
    );
    let refusal = last_system_text(&app, AgentId(0));
    assert!(
        refusal.starts_with("/find isn't available in minimal mode"),
        "got: {refusal:?}"
    );
    assert!(
        refusal.contains("Run /fullscreen"),
        "the refusal must name the way out, got: {refusal:?}"
    );
}

#[test]
fn fullscreen_mode_blocks_minimal_only_slash_command() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Fullscreen;
    let effects = dispatch_send_prompt(&mut app, "/expand".into());
    assert!(effects.is_empty(), "got: {effects:?}");
    let refusal = last_system_text(&app, AgentId(0));
    assert_eq!(
        refusal,
        "/expand isn't available in fullscreen mode: press Tab to focus the scrollback, \
         then → on the block."
    );
}

#[test]
fn mode_switcher_in_its_own_mode_says_you_are_already_there() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    let effects = dispatch_send_prompt(&mut app, "/minimal".into());
    assert!(effects.is_empty(), "got: {effects:?}");
    assert_eq!(
        last_system_text(&app, AgentId(0)),
        "You're already in minimal mode."
    );
}

/// Inline (`--no-alt-screen`) is a full TUI, so fullscreen-only commands run there.
/// The gate keys off "is minimal", not "is `ScreenMode::Fullscreen`".
#[test]
fn non_minimal_mode_allows_fullscreen_pane_slash_command() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Inline;
    let _ = dispatch_send_prompt(&mut app, "/find foo".into());
    assert!(
        !scrollback_has_system_text(&app, AgentId(0), "isn't available"),
        "the gate must not fire outside minimal mode"
    );
}

#[test]
fn minimal_mode_allows_mode_agnostic_slash_command() {
    let mut app = test_app_with_agent();
    app.screen_mode = crate::app::ScreenMode::Minimal;
    // `/help` is a minimal-native command (opens the command palette).
    let _ = dispatch_send_prompt(&mut app, "/help".into());
    assert!(
        !scrollback_has_system_text(&app, AgentId(0), "isn't available"),
        "denylist default must keep mode-agnostic commands available"
    );
}

// ── /queue (ShowQueue) dispatch tests ───────────────────────────────

#[test]
fn show_queue_empty_commits_empty_message() {
    let mut app = test_app_with_agent();
    let before = agent_scrollback_len(&app);
    let effects = dispatch(Action::ShowQueue, &mut app);
    assert!(effects.is_empty(), "got: {effects:?}");
    assert_eq!(agent_scrollback_len(&app), before + 1);
    assert_eq!(last_system_text(&app, AgentId(0)), "Queue is empty.");
}

#[test]
fn show_queue_lists_local_prompts_in_order() {
    let mut app = test_app_with_agent();
    {
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.session.enqueue_prompt("first prompt".to_string());
        agent
            .session
            .enqueue_prompt("second\nwith two lines".to_string());
    }
    let effects = dispatch(Action::ShowQueue, &mut app);
    assert!(effects.is_empty(), "got: {effects:?}");
    let text = last_system_text(&app, AgentId(0));
    assert!(text.contains("Queued prompts (2):"), "got: {text:?}");
    assert!(text.contains("#1  first prompt"), "got: {text:?}");
    // Multi-line prompts collapse to the first line plus a count suffix
    assert!(text.contains("#2  second  (+1 more line)"), "got: {text:?}");
}

#[test]
fn show_queue_no_active_agent_is_noop() {
    let mut app = test_app();
    let effects = dispatch(Action::ShowQueue, &mut app);
    assert!(effects.is_empty(), "ShowQueue without an agent is a no-op");
}

// ── Send-now cancel marker suppression (PromptResponse rail) ────────

/// Count of "Turn cancelled by user …" marker blocks in the agent's scrollback.
fn count_cancelled_markers(app: &AppView, id: AgentId) -> usize {
    let agent = &app.agents[&id];
    (0..agent.scrollback.len())
        .filter(|i| {
            matches!(
                agent.scrollback.entry(*i).map(|e| &e.block),
                Some(RenderBlock::SessionEvent(ev))
                    if matches!(ev.event, SessionEvent::TurnCancelled { .. })
            )
        })
        .count()
}

/// Count of "Worked for …" marker blocks (parked or terminal).
fn count_completed_markers(app: &AppView, id: AgentId) -> usize {
    let agent = &app.agents[&id];
    (0..agent.scrollback.len())
        .filter(|i| {
            matches!(
                agent.scrollback.entry(*i).map(|e| &e.block),
                Some(RenderBlock::SessionEvent(ev))
                    if matches!(ev.event, SessionEvent::TurnCompleted { .. })
            )
        })
        .count()
}

/// W-TUI-78: a finished turn's row shows the turn's tokens (`_meta.usage` input plus output over every model call).
#[test]
fn w_tui_78_finished_turn_shows_its_token_count() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    let mut meta = serde_json::Map::new();
    meta.insert(
        "usage".into(),
        serde_json::json!({"inputTokens": 12_000, "outputTokens": 345, "totalTokens": 12_345, "modelCalls": 3}),
    );
    let _ = dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn).meta(Some(meta))),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );
    let agent = &app.agents[&id];
    let row = (0..agent.scrollback.len())
        .find_map(|i| match agent.scrollback.entry(i).map(|e| &e.block) {
            Some(RenderBlock::SessionEvent(ev))
                if matches!(ev.event, SessionEvent::TurnCompleted { .. }) =>
            {
                Some(ev.event.message())
            }
            _ => None,
        })
        .expect("the finished turn has its row");
    assert!(row.ends_with(" · 12.3k tokens"), "got: {row:?}");
}

/// A cancelled `PromptResponse` for the running turn, optionally stamped `_meta.cancelTrigger`.
fn cancelled_prompt_response(id: AgentId, cancel_trigger: Option<&str>) -> Action {
    let mut meta = serde_json::Map::new();
    if let Some(t) = cancel_trigger {
        meta.insert("cancelTrigger".into(), serde_json::Value::String(t.into()));
    }
    let pr = if meta.is_empty() {
        acp::PromptResponse::new(acp::StopReason::Cancelled)
    } else {
        acp::PromptResponse::new(acp::StopReason::Cancelled).meta(Some(meta))
    };
    Action::TaskComplete(TaskResult::PromptResponse {
        agent_id: id,
        result: Ok(pr),
        http_status: None,
        verdicts: None,
        prompt_id: None,
    })
}

#[test]
fn hook_blocked_prompt_waits_for_an_explicit_resend() {
    use crate::app::actions::PromptBlockChoice;
    use crate::app::turn_completion::{CANCELLATION_CATEGORY_KEY, HOOK_DENIED_CATEGORY};

    for reload in [false, true] {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        dispatch(Action::SendPrompt("first message".into()), &mut app);
        let mut meta = acp::Meta::new();
        meta.insert(
            CANCELLATION_CATEGORY_KEY.into(),
            HOOK_DENIED_CATEGORY.into(),
        );
        dispatch(
            Action::TaskComplete(TaskResult::PromptResponse {
                agent_id: id,
                result: Ok(acp::PromptResponse::new(acp::StopReason::Cancelled).meta(Some(meta))),
                http_status: None,
                verdicts: None,
                prompt_id: None,
            }),
            &mut app,
        );
        let agent = app.agents.get_mut(&id).unwrap();
        let row_id = agent.session.pending_prompts.front().unwrap().id;
        assert!(agent.question_view.is_some());

        let effects = if reload {
            agent.begin_session_reload(1);
            assert!(agent.finalize_reload_and_maybe_adopt(1, true, None));
            dispatch(Action::DrainQueue, &mut app)
        } else {
            dispatch(Action::SendPrompt("another message".into()), &mut app)
        };
        assert!(effects.is_empty(), "reload={reload}: {effects:?}");
        let agent = app.agents.get_mut(&id).unwrap();
        assert_eq!(agent.session.pending_prompts[0].id, row_id);
        assert!(agent.question_view.take().is_some());
        let effects = dispatch(
            Action::PromptBlockAnswered {
                row_id,
                choice: PromptBlockChoice::Resend,
            },
            &mut app,
        );
        assert!(effects.iter().any(|effect| matches!(
            effect,
            Effect::SendPrompt { .. } | Effect::SendPromptBlocks { .. }
        )));
        let sent = app.agents[&id].session.in_flight_prompt.as_ref().unwrap();
        assert!(sent.text.as_str().starts_with("first message"), "{sent:?}");
    }
}

/// A `_meta.cancelTrigger: "send_now"` turn end renders no cancel/completed marker.
#[test]
fn send_now_cancel_via_wire_meta_pushes_no_cancelled_marker() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    assert!(app.agents[&id].session.state.is_turn_running());

    let _ = dispatch(cancelled_prompt_response(id, Some("send_now")), &mut app);

    assert!(app.agents[&id].session.state.is_idle());
    assert_eq!(
        count_cancelled_markers(&app, id),
        0,
        "a send-now cancel must not render the cancelled marker"
    );
    assert_eq!(
        count_completed_markers(&app, id),
        0,
        "no substitute 'Worked for' for the cancelled turn either"
    );
}

/// Control: a plain cancel (no meta, no expectation) still renders its marker.
#[test]
fn plain_cancel_still_pushes_cancelled_marker() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    // The turn already produced output, so Ctrl+C takes the standard cancel path, not the rewind
    app.agents.get_mut(&id).unwrap().session.in_flight_prompt = None;
    let _ = dispatch(Action::CancelTurn, &mut app);
    assert!(app.agents[&id].session.state.is_cancelling());

    let _ = dispatch(cancelled_prompt_response(id, None), &mut app);

    assert!(app.agents[&id].session.state.is_idle());
    assert_eq!(
        count_cancelled_markers(&app, id),
        1,
        "a real user cancel keeps its marker"
    );
}

/// A non-"send_now" wire trigger wins over the client-side expectation (marker renders).
#[test]
fn non_send_now_wire_trigger_wins_over_client_expectation() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    app.agents.get_mut(&id).unwrap().expect_send_now_cancel = Some("p-send-now".into());

    let _ = dispatch(cancelled_prompt_response(id, Some("ctrl_c")), &mut app);

    assert_eq!(
        count_cancelled_markers(&app, id),
        1,
        "an explicit non-send-now wire trigger must render the marker"
    );
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "the expectation is consumed at every driver turn end"
    );
}

/// Older-shell fallback: `SendPromptNow` arms the expectation; a meta-less cancel is suppressed.
#[test]
fn send_prompt_now_dispatch_arms_expectation_and_suppresses_marker() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    app.agents.get_mut(&id).unwrap().front_message_committed = true;

    let effects = dispatch(
        Action::SendPromptNow {
            text: "run this instead".into(),
            images: vec![],
            chip_elements: Vec::new(),
            image_notice: None,
        },
        &mut app,
    );
    assert!(matches!(effects.as_slice(), [Effect::SendPromptNow { .. }]));
    assert!(
        app.agents[&id].expect_send_now_cancel.is_some(),
        "send-now dispatch must arm the cancel expectation"
    );

    let _ = dispatch(cancelled_prompt_response(id, None), &mut app);

    assert_eq!(
        count_cancelled_markers(&app, id),
        0,
        "the expected send-now cancel must not render the cancelled marker"
    );
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "the expectation is consumed by the turn end"
    );
}

/// Older-shell control: a plain `SendPrompt` during a held wait stays unarmed, so a meta-less cancel still renders its marker.
#[test]
fn plain_send_during_blocking_wait_does_not_arm_and_meta_less_cancel_is_visible() {
    use crate::app::agent_view::test_fixtures::simulate_task_output_wait;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "an idle-drain send must NOT arm the expectation"
    );
    simulate_task_output_wait(app.agents.get_mut(&id).unwrap(), "bg-1");

    let effects = dispatch(Action::SendPrompt("wake up and do this".into()), &mut app);
    let prompt_id = match effects.as_slice() {
        [Effect::SendPrompt { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("mid-turn plain prompt takes the immediate server send, got {other:?}"),
    };
    let agent = &app.agents[&id];
    assert!(
        agent.expect_send_now_cancel.is_none(),
        "a plain send into a held wait must not arm send-now"
    );
    assert!(
        agent.follow_without_jump_prompt_id.is_none(),
        "a plain send must not pin follow-without-jump"
    );
    assert!(
        !agent.send_now_painted_blocks.contains_key(&prompt_id),
        "a plain send must not paint a speculative send-now block"
    );

    let _ = dispatch(cancelled_prompt_response(id, None), &mut app);
    assert_eq!(
        count_cancelled_markers(&app, id),
        1,
        "older-shell meta-less cancel after an unarmed plain send stays visible"
    );
}

/// Modern shell: wire `cancelTrigger=send_now` suppresses the marker without a pager arm.
#[test]
fn plain_send_during_blocking_wait_trusts_wire_send_now_trigger() {
    use crate::app::agent_view::test_fixtures::simulate_task_output_wait;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    simulate_task_output_wait(app.agents.get_mut(&id).unwrap(), "bg-1");

    let effects = dispatch(Action::SendPrompt("wake up and do this".into()), &mut app);
    let prompt_id = match effects.as_slice() {
        [Effect::SendPrompt { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("mid-turn plain prompt takes the immediate server send, got {other:?}"),
    };
    let agent = &app.agents[&id];
    assert!(agent.expect_send_now_cancel.is_none());
    assert!(agent.follow_without_jump_prompt_id.is_none());
    assert!(!agent.send_now_painted_blocks.contains_key(&prompt_id));

    let _ = dispatch(cancelled_prompt_response(id, Some("send_now")), &mut app);
    assert_eq!(count_cancelled_markers(&app, id), 0);
    assert_eq!(
        count_completed_markers(&app, id),
        0,
        "no substitute completed marker for a wire send-now cancel"
    );
}

/// Pending foreground-subagent UI: a confirmed held row stays reachable and actionable.
#[test]
fn plain_send_during_pending_subagent_wait_keeps_confirmed_queue_row_reachable() {
    use crate::app::agent_view::{ActivePane, test_fixtures::simulate_subagent_wait};
    use crate::app::app_view::InputOutcome;
    use crate::app::prompt_queue::QueueEntryWire;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    use fuigo_acp_lib::AcpClientMessage;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    let running_prompt_id = app.agents[&id]
        .session
        .current_prompt_id
        .clone()
        .expect("idle drain starts a running turn");
    simulate_subagent_wait(app.agents.get_mut(&id).unwrap());

    const HELD: &str = "interrupt the subagent";
    let effects = dispatch(Action::SendPrompt(HELD.into()), &mut app);
    let prompt_id = match effects.as_slice() {
        [Effect::SendPrompt { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("plain prompt takes the immediate server send, got {other:?}"),
    };
    {
        let agent = &app.agents[&id];
        assert!(agent.expect_send_now_cancel.is_none());
        assert!(agent.follow_without_jump_prompt_id.is_none());
        assert!(!agent.send_now_painted_blocks.contains_key(&prompt_id));
    }

    const AUTH_VERSION: u64 = 3;
    let params = serde_json::json!({
        "sessionId": "test-session",
        "entries": [{
            "id": prompt_id,
            "version": AUTH_VERSION,
            "kind": "prompt",
            "text": HELD,
            "position": 0,
        }],
        "runningPromptId": running_prompt_id,
    });
    let (response_tx, _rx) = tokio::sync::oneshot::channel();
    crate::app::acp_handler::handle(
        AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
            request: acp::ExtNotification::new(
                "fuigo/queue/changed",
                std::sync::Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
            ),
            response_tx,
        }),
        &mut app,
    );

    {
        let agent = &app.agents[&id];
        assert_eq!(
            agent.shared_queue.as_slice(),
            [QueueEntryWire {
                id: prompt_id.clone(),
                version: AUTH_VERSION,
                owner: None,
                last_editor: None,
                kind: "prompt".into(),
                send_as_text: false,
                text: HELD.into(),
                position: 0,
                combined_texts: None,
            }]
        );
    }

    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.sync_queue_pane();
        assert!(!agent.visible_queue_is_empty());
        let ids = agent.queue.entry_ids();
        assert_eq!(ids.len(), 1, "confirmed held row must be the only pane row");
        let row = agent
            .queue
            .row_ref(ids[0])
            .expect("synced pane row is resolvable");
        assert_eq!(row.server_id.as_deref(), Some(prompt_id.as_str()));
        assert_eq!(row.version, AUTH_VERSION);
    }

    let _ = dispatch(Action::ShowQueue, &mut app);
    let queue_text = last_system_text(&app, id);
    assert!(
        queue_text.contains(HELD),
        "/queue must list the confirmed prompt, got {queue_text:?}"
    );

    app.registry = crate::actions::ActionRegistry::non_vscode_for_test();
    app.agents.get_mut(&id).unwrap().hide_queue_pane();
    let outcome = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Char(';'),
        KeyModifiers::CONTROL,
    )));
    assert!(
        matches!(outcome, InputOutcome::Changed),
        "Ctrl+; must toggle the queue overlay, got {outcome:?}"
    );
    {
        let agent = app.agents.get_mut(&id).unwrap();
        assert!(agent.queue.overlay.visible, "Ctrl+; must show the overlay");
        assert!(agent.queue.overlay.focused, "Ctrl+; must focus the overlay");
        assert_eq!(agent.active_pane, ActivePane::Queue);
        let ids = agent.queue.entry_ids();
        assert_eq!(ids.len(), 1);
        let row = agent
            .queue
            .row_ref(ids[0])
            .expect("overlay still has the row");
        assert_eq!(row.server_id.as_deref(), Some(prompt_id.as_str()));
        assert_eq!(row.version, AUTH_VERSION);
        agent.queue.list_state.select_by_id(ids[0]);
    }

    let outcome = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::CONTROL,
    )));
    assert!(
        matches!(
            outcome,
            InputOutcome::Action(Action::QueueInterjectShared {
                ref id,
                expected_version,
                new_text: None,
            }) if id == &prompt_id && expected_version == AUTH_VERSION
        ),
        "queue send-now must target the confirmed row, got {outcome:?}"
    );
}

/// A plain mid-turn prompt (no held wait) must not arm the expectation.
#[test]
fn plain_send_while_streaming_does_not_arm_expectation() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);

    let _ = dispatch(Action::SendPrompt("follow-up".into()), &mut app);
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "a queued follow-up outside a held wait must not arm the expectation"
    );

    let _ = dispatch(Action::CancelTurn, &mut app);
    let _ = dispatch(cancelled_prompt_response(id, None), &mut app);
    assert_eq!(
        count_cancelled_markers(&app, id),
        1,
        "the later real cancel keeps its marker"
    );
}

/// Queue-pane "Send now" of a server row arms the expectation (older-shell fallback).
#[test]
fn queue_interject_shared_arms_expectation_while_running() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    app.agents.get_mut(&id).unwrap().front_message_committed = true;

    let effects = dispatch(
        Action::QueueInterjectShared {
            id: "srv-row-1".into(),
            expected_version: 1,
            new_text: None,
        },
        &mut app,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::QueueInterject { .. }]
    ));
    assert_eq!(
        app.agents[&id].expect_send_now_cancel.as_deref(),
        Some("srv-row-1"),
        "server-row send-now must arm the cancel expectation"
    );
    assert!(
        !app.agents[&id].is_self_originated_prompt("srv-row-1"),
        "a row queued by another window gets no reply here; its turn ends from the broadcast"
    );
}

/// During an active goal the shell promotes a send-now WITHOUT cancelling.
/// Neither `SendPromptNow` nor a server-row send-now may arm the expectation; a stale arm would mute a later real cancel's marker.
#[test]
fn send_now_during_active_goal_does_not_arm_expectation() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.front_message_committed = true;
        agent.goal_state = Some(crate::app::agent::GoalDisplayState::test_stub());
    }

    let effects = dispatch(
        Action::SendPromptNow {
            text: "goal steer".into(),
            images: vec![],
            chip_elements: Vec::new(),
            image_notice: None,
        },
        &mut app,
    );
    assert!(matches!(effects.as_slice(), [Effect::SendPromptNow { .. }]));
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "goal turns promote without cancelling; the expectation must stay unarmed"
    );
    assert_eq!(app.agents[&id].send_now_painted_blocks.len(), 1);

    // The first message has reached the shell; until then the next one waits behind it.
    app.agents
        .get_mut(&id)
        .unwrap()
        .send_now_awaiting_confirm
        .clear();
    let effects = dispatch(
        Action::QueueInterjectShared {
            id: "srv-row-goal".into(),
            expected_version: 1,
            new_text: None,
        },
        &mut app,
    );
    assert!(matches!(
        effects.as_slice(),
        [Effect::QueueInterject { .. }]
    ));
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "server-row send-now during a goal must stay unarmed too"
    );
}

/// An active-goal Send Now paints an optimistic user block.
/// It relies on the interjection notification to claim it in place.
/// The prompt's RPC resolves as removed-without-running (the expected outcome of routing the Send Now as an interjection).
/// That takes the non-running `PromptResponse` path, but it must NOT retire the painted block before its interjection claim arrives.
/// Otherwise the message is dropped and re-pushed at the scrollback end (flicker / reorder).
#[test]
fn goal_send_now_painted_block_survives_removed_from_queue_response() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.front_message_committed = true;
        agent.goal_state = Some(crate::app::agent::GoalDisplayState::test_stub());
    }

    let effects = dispatch(
        Action::SendPromptNow {
            text: "goal steer".into(),
            images: vec![],
            chip_elements: Vec::new(),
            image_notice: None,
        },
        &mut app,
    );
    let painted_pid = match effects.as_slice() {
        [Effect::SendPromptNow { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("goal send-now takes the immediate server send, got {other:?}"),
    };
    let block_entry = {
        let agent = &app.agents[&id];
        assert!(agent.is_self_originated_prompt(&painted_pid));
        assert!(
            agent.is_send_now_awaiting_interjection_claim(&painted_pid),
            "the goal Send Now block must be awaiting its interjection claim"
        );
        agent.send_now_painted_blocks[&painted_pid].0
    };

    // The queued prompt's RPC resolves without becoming the running turn.
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn).meta(
                serde_json::json!({ "promptId": painted_pid })
                    .as_object()
                    .cloned(),
            )),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    assert!(
        agent.send_now_painted_blocks.contains_key(&painted_pid),
        "the painted block must survive the removed-from-queue response",
    );
    assert!(
        agent.scrollback.index_of_id(block_entry).is_some(),
        "the block must stay in place (not dropped / re-pushed at the end)",
    );
}

#[test]
fn goal_send_now_claims_the_painted_row_from_another_window() {
    use crate::app::app_view::InputOutcome;
    use fuigo_acp_lib::AcpClientMessage;

    let notify = |app: &mut AppView, method: &'static str, params: serde_json::Value| {
        let (response_tx, _rx) = tokio::sync::oneshot::channel();
        crate::app::acp_handler::handle(
            AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                request: acp::ExtNotification::new(
                    method,
                    Arc::from(serde_json::value::to_raw_value(&params).unwrap()),
                ),
                response_tx,
            }),
            app,
        );
    };

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    let agent = &mut app.agents[&id];
    agent.front_message_committed = true;
    agent.goal_state = Some(crate::app::agent::GoalDisplayState::test_stub());
    let running_prompt_id = agent.session.current_prompt_id.clone();
    let peer_row = "peer-row";
    let text = "goal steer";

    notify(
        &mut app,
        "fuigo/queue/changed",
        serde_json::json!({
            "sessionId": "test-session",
            "entries": [{ "id": peer_row, "version": 1, "owner": "peer-window",
                          "kind": "prompt", "text": text, "position": 0 }],
            "runningPromptId": running_prompt_id,
        }),
    );
    let agent = &mut app.agents[&id];
    assert!(!agent.is_self_originated_prompt(peer_row));
    agent.sync_queue_pane();
    let row = agent.queue.entry_ids()[0];
    let InputOutcome::Action(action) = agent.force_interject_queue_row(row) else {
        panic!("the shared row must be sendable");
    };
    assert!(matches!(
        dispatch(action, &mut app).as_slice(),
        [Effect::QueueInterject { id, expected_version: 1, new_text: None, .. }]
            if id.as_str() == peer_row
    ));
    let entry_id = app.agents[&id].send_now_painted_blocks[peer_row].0;

    // The row can disappear before its interjection notification arrives.
    notify(
        &mut app,
        "fuigo/queue/changed",
        serde_json::json!({
            "sessionId": "test-session",
            "entries": [],
            "runningPromptId": running_prompt_id,
        }),
    );
    assert!(app.agents[&id].scrollback.index_of_id(entry_id).is_some());
    notify(
        &mut app,
        "fuigo/session/interjection",
        serde_json::json!({
            "sessionId": "test-session",
            "text": text,
            "interjectionId": peer_row,
        }),
    );

    let agent = &app.agents[&id];
    assert!(!agent.send_now_painted_blocks.contains_key(peer_row));
    let mut bubbles = agent
        .scrollback
        .entries_in_range(0..agent.scrollback.len())
        .into_iter()
        .filter(
            |entry| matches!(&entry.block, RenderBlock::UserPrompt(block) if block.text == text),
        );
    let bubble = bubbles.next().expect("the peer message must stay visible");
    assert_eq!(bubble.id, entry_id);
    assert!(matches!(&bubble.block, RenderBlock::UserPrompt(block) if block.is_interjection));
    assert!(
        bubbles.next().is_none(),
        "the interjection must reuse the painted message"
    );
}

/// Send-now during a reconnect outage must not fire into the dead channel; the payload is requeued locally (the producer already consumed it).
#[test]
fn send_prompt_now_during_reconnect_requeues_locally() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    app.reconnect_pending = true;

    let effects = dispatch(
        Action::SendPromptNow {
            text: "typed mid-outage".into(),
            images: vec![],
            chip_elements: Vec::new(),
            image_notice: None,
        },
        &mut app,
    );
    assert!(
        effects.is_empty(),
        "no effect may fire while reconnecting, got {effects:?}"
    );
    let agent = &app.agents[&id];
    assert_eq!(
        agent
            .session
            .pending_prompts
            .front()
            .map(|p| p.text.as_str()),
        Some("typed mid-outage"),
        "the consumed payload must be requeued at the front"
    );
    assert!(
        agent.expect_send_now_cancel.is_none(),
        "no expectation may be armed for a send that never left"
    );
    assert!(agent.toast.is_some(), "the outage must explain itself");
}

/// A failed send-now RPC requeues its payload (front) instead of silently dropping the message, and retires the optimistic queue echo.
#[test]
fn failed_send_now_requeues_payload_and_retires_echo() {
    use agent_client_protocol as acp;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);

    let effects = dispatch(
        Action::SendPromptNow {
            text: "gets lost on the wire".into(),
            images: vec![],
            chip_elements: Vec::new(),
            image_notice: None,
        },
        &mut app,
    );
    let prompt_id = match effects.as_slice() {
        [Effect::SendPromptNow { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("expected SendPromptNow effect, got {other:?}"),
    };
    assert!(
        app.agents[&id]
            .shared_queue
            .iter()
            .any(|e| e.id == prompt_id),
        "the optimistic echo must be visible before the failure"
    );

    let _ = dispatch(
        Action::TaskComplete(TaskResult::SendPromptNowFailed {
            agent_id: id,
            session_id: acp::SessionId::new("test-session"),
            prompt_id: prompt_id.clone(),
            error: "transport closed".into(),
            http_status: None,
            verdicts: None,
            blocks: Some(vec![acp::ContentBlock::Text(acp::TextContent::new(
                "gets lost on the wire".to_string(),
            ))]),
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    assert_eq!(
        agent
            .session
            .pending_prompts
            .front()
            .map(|p| p.text.as_str()),
        Some("gets lost on the wire"),
        "the failed payload must be requeued at the front"
    );
    assert!(
        !agent.shared_queue.iter().any(|e| e.id == prompt_id),
        "the optimistic echo must be retired"
    );
    assert!(agent.toast.is_some(), "the failure must explain itself");
}

/// An image-bearing prompt submitted during a parked sendable wait routes through send-now (images ride as content blocks).
/// It must not silently hold in the local queue behind the wait.
#[test]
fn image_prompt_during_sendable_wait_routes_to_send_now() {
    use crate::app::agent_view::test_fixtures::simulate_task_output_wait;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    simulate_task_output_wait(app.agents.get_mut(&id).unwrap(), "bg-1");

    let img = crate::prompt_images::from_clipboard_data(&crate::clipboard::ImageData {
        data: vec![1, 2, 3],
        mime_type: "image/png".into(),
    });
    {
        let agent = app.agents.get_mut(&id).unwrap();
        // A real chip insert: `drain_images` reconciles against live textarea elements, so a bare `images.push` would be dropped as stale
        agent.prompt.insert_image(img).unwrap();
    }

    let effects = dispatch(Action::SendPrompt("look at [Image #1]".into()), &mut app);
    match effects.as_slice() {
        [Effect::SendPromptNow { blocks, .. }] => {
            assert!(
                blocks
                    .iter()
                    .any(|b| matches!(b, acp::ContentBlock::Image(_))),
                "the pasted image must ride the send-now blocks"
            );
        }
        other => {
            panic!("expected SendPromptNow for an image prompt in a sendable wait, got {other:?}")
        }
    }
    let agent = &app.agents[&id];
    assert!(
        agent.session.pending_prompts.is_empty(),
        "the message must not ALSO be held in the local queue"
    );
    assert!(
        agent.prompt.images.is_empty(),
        "the composer images must be consumed by the send"
    );
}

/// The local drip-feed drain must hold while a non-running server row exists.
/// The shell owns the next turn (its `running_prompt_id` broadcast starts it).
/// Draining locally would promote a bogus local turn that swallows the real turn's deltas.
#[test]
fn local_drain_holds_while_server_row_queued() {
    use crate::app::dispatch::queue::maybe_drain_queue;
    use crate::app::dispatch::tests::enqueue_local;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    enqueue_local(&mut app, id, "local follow-up");
    app.agents.get_mut(&id).unwrap().shared_queue =
        vec![crate::app::prompt_queue::QueueEntryWire {
            id: "srv-1".into(),
            version: 0,
            owner: None,
            last_editor: None,
            kind: "prompt".into(),
            send_as_text: false,
            text: "server-owned next".into(),
            position: 0,
            combined_texts: None,
        }];

    let agent = app.agents.get_mut(&id).unwrap();
    assert!(agent.session.state.is_idle());
    let effects = maybe_drain_queue(agent, &mut app.pending_image_notices).effects;
    assert!(
        effects.is_empty(),
        "local drain must hold while the server owns the next turn, got {effects:?}"
    );
    assert_eq!(
        agent.session.pending_prompts.len(),
        1,
        "the local row must stay queued"
    );

    // The running server row does NOT hold the drain (it is the in-flight turn, not a queued one)
    // Once it's marked running and the turn ends, the local row drains normally
    agent.session.current_prompt_id = Some("srv-1".into());
    let effects = maybe_drain_queue(agent, &mut app.pending_image_notices).effects;
    assert!(
        matches!(effects.as_slice(), [Effect::SendPrompt { .. }]),
        "a running-only shared queue must not hold the local drain, got {effects:?}"
    );
}

/// A real turn start clears a stale expectation (so a later Ctrl+C keeps its marker).
#[test]
fn stale_expectation_cleared_on_next_turn_start() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().expect_send_now_cancel = Some("p-stale".into());

    dispatch(Action::SendPrompt("fresh turn".into()), &mut app);
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "turn start must clear a stale expectation"
    );

    // Real Ctrl+C on the fresh turn keeps its marker (stash dropped, so the standard path runs)
    app.agents.get_mut(&id).unwrap().session.in_flight_prompt = None;
    let _ = dispatch(Action::CancelTurn, &mut app);
    let _ = dispatch(cancelled_prompt_response(id, None), &mut app);
    assert_eq!(count_cancelled_markers(&app, id), 1);
}

/// An explicit user cancel supersedes a pending send-now expectation (marker renders).
#[test]
fn interactive_cancel_supersedes_send_now_expectation() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.expect_send_now_cancel = Some("p-send-now".into());
        agent.session.in_flight_prompt = None;
    }

    let _ = dispatch(Action::CancelTurn, &mut app);
    assert!(
        app.agents[&id].expect_send_now_cancel.is_none(),
        "an interactive cancel must clear the send-now expectation"
    );

    let _ = dispatch(cancelled_prompt_response(id, None), &mut app);
    assert_eq!(
        count_cancelled_markers(&app, id),
        1,
        "the interactive cancel keeps its marker"
    );
}

/// A modern send-now cancel out of a park leaves no markers: the park is markerless and wire `cancelTrigger=send_now` suppresses the cancel marker.
#[test]
fn send_now_cancel_after_park_leaves_no_markers() {
    use crate::app::agent_view::test_fixtures::{count_turn_markers, simulate_task_output_wait};

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    simulate_task_output_wait(app.agents.get_mut(&id).unwrap(), "bg-1");
    assert_eq!(
        count_turn_markers(&app.agents[&id]),
        0,
        "a park writes no marker"
    );

    let _ = dispatch(Action::SendPrompt("next thing".into()), &mut app);
    let _ = dispatch(cancelled_prompt_response(id, Some("send_now")), &mut app);

    assert_eq!(count_cancelled_markers(&app, id), 0);
    assert_eq!(
        count_completed_markers(&app, id),
        0,
        "no completed marker renders for the cancelled parked turn"
    );
}

/// Shell-suggestion async gate 1: a debounce expiring after the user left bash mode fetches nothing.
/// A stale timer must not fire a suggest request for chat text.
/// Positive control: still in bash mode, the fetch fires.
#[test]
fn suggestion_debounce_after_bash_exit_fetches_nothing() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
        agent.prompt.suggestions.enabled = true;
        agent.prompt.textarea.insert_str("git st");
        agent
            .prompt
            .suggestions
            .text_changed("git st", false, false);
        agent.prompt.suggestions.generation()
    };

    // Positive control: in bash mode, the expired debounce fetches.
    let effects = dispatch(
        Action::TaskComplete(TaskResult::SuggestionDebounceExpired {
            agent_id: id,
            generation,
        }),
        &mut app,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchShellSuggestions { .. })),
        "in-mode debounce must fetch: {effects:?}"
    );

    // Mode exited between debounce arm and expiry: no fetch.
    app.agents.get_mut(&id).unwrap().prompt_input_mode =
        crate::app::agent_view::PromptInputMode::Normal;
    let effects = dispatch(
        Action::TaskComplete(TaskResult::SuggestionDebounceExpired {
            agent_id: id,
            generation,
        }),
        &mut app,
    );
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::FetchShellSuggestions { .. })),
        "post-exit debounce must fetch nothing: {effects:?}"
    );
}

/// Shell-suggestion async gate 2: a response landing after the user left bash mode is dropped wholesale.
/// No ghost, no dropdown items over the normal-mode chat draft.
#[test]
fn suggestions_landing_after_bash_exit_are_dropped() {
    use crate::views::suggestion_controller::{
        CompletionItemParsed, GhostSuggestionParsed, SuggestResponseParsed,
        SuggestionSource as ShellSuggestionSource,
    };

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
        agent.prompt.suggestions.enabled = true;
        agent.prompt.textarea.insert_str("git st");
        agent
            .prompt
            .suggestions
            .text_changed("git st", false, false);
        // Leave bash mode with the fetch in flight.
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Normal;
        agent.prompt.suggestions.generation()
    };

    let response = SuggestResponseParsed {
        ghost: Some(GhostSuggestionParsed {
            suffix: "atus --porcelain".into(),
            source: ShellSuggestionSource::History,
        }),
        completions: vec![CompletionItemParsed {
            display: "git status --porcelain".into(),
            description: String::new(),
            insert_text: "git status --porcelain".into(),
            source: ShellSuggestionSource::History,
            priority: 10,
            replace_range: Some(0..6),
            token_text: None,
            truncated: false,
        }],
        generation,
    };
    let effects = dispatch(
        Action::TaskComplete(TaskResult::ShellSuggestionsLoaded {
            agent_id: id,
            response,
            request_text: "git st".into(),
            request_cursor: "git st".len(),
        }),
        &mut app,
    );
    assert!(effects.is_empty(), "landing is a no-op: {effects:?}");
    let agent = &app.agents[&id];
    assert!(
        !agent.prompt.has_ghost_text(),
        "no ghost may appear over the normal-mode draft"
    );
    assert!(agent.prompt.suggestions.dropdown.items.is_empty());
}

/// The always-on pipeline end to end, with the `FUIGO_SUGGESTIONS` env flag OFF.
/// Tab fires a deterministic fetch, and the response that lands behaves like Tab in a terminal.
/// A single file candidate splices in place immediately and the drill-down refetch rides out with the dispatch.
#[test]
fn tab_fetch_landing_insta_accepts_single_candidate_always_on() {
    use crate::views::suggestion_controller::{
        CompletionItemParsed, SuggestResponseParsed, SuggestionSource as ShellSuggestionSource,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
        agent.prompt.suggestions.enabled = false;
        agent.prompt.textarea.insert_str("cat no");

        let _ = agent.handle_prompt_key_for_test(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let generation = agent
            .pending_effects
            .iter()
            .find_map(|e| match e {
                Effect::FetchShellSuggestions {
                    generation,
                    include_ai: false,
                    ..
                } => Some(*generation),
                _ => None,
            })
            .expect("Tab must fire a deterministic fetch");
        // The event loop would drain these into execution; clear for the landing assertion below
        agent.pending_effects.clear();
        generation
    };

    let response = SuggestResponseParsed {
        ghost: None,
        completions: vec![CompletionItemParsed {
            display: "notes.md".into(),
            description: String::new(),
            insert_text: "cat notes.md".into(),
            source: ShellSuggestionSource::FilePath,
            priority: 2,
            replace_range: Some(4..6),
            token_text: Some("notes.md".into()),
            truncated: false,
        }],
        generation,
    };
    let effects = dispatch(
        Action::TaskComplete(TaskResult::ShellSuggestionsLoaded {
            agent_id: id,
            response,
            request_text: "cat no".into(),
            request_cursor: "cat no".len(),
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), "cat notes.md", "insta-accepted");
    assert!(!agent.prompt.completion_dropdown_open());
    assert!(
        !agent.prompt.has_ghost_text(),
        "no ghost without the env flag"
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::FetchShellSuggestions {
                include_ai: false,
                ..
            }
        )),
        "the accept's drill-down refetch must ride out with the dispatch: {effects:?}"
    );
}

/// Same pipeline with an ambiguous candidate set: the response that lands opens the dropdown (and installs no ghost); the user picks with arrows and Tab.
/// History rows model an OLD shell (new shells honor `tokenOnly` and send none on Tab fetches); a whole-line set must still just open the dropdown.
#[test]
fn tab_fetch_landing_opens_dropdown_for_ambiguous_set_always_on() {
    use crate::views::suggestion_controller::{
        CompletionItemParsed, GhostSuggestionParsed, SuggestResponseParsed,
        SuggestionSource as ShellSuggestionSource,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
        agent.prompt.suggestions.enabled = false;
        agent.prompt.textarea.insert_str("git st");
        let _ = agent.handle_prompt_key_for_test(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        agent.pending_effects.clear();
        agent.prompt.suggestions.generation()
    };

    let history_item = |line: &str| CompletionItemParsed {
        display: line.to_owned(),
        description: String::new(),
        insert_text: line.to_owned(),
        source: ShellSuggestionSource::History,
        priority: 10,
        replace_range: Some(0..6),
        token_text: None,
        truncated: false,
    };
    let response = SuggestResponseParsed {
        // The shell still sends a ghost for history matches; without the env flag it must not render
        ghost: Some(GhostSuggestionParsed {
            suffix: "atus --porcelain-A".into(),
            source: ShellSuggestionSource::History,
        }),
        completions: vec![
            history_item("git status --porcelain-A"),
            history_item("git status --porcelain-B"),
        ],
        generation,
    };
    let _ = dispatch(
        Action::TaskComplete(TaskResult::ShellSuggestionsLoaded {
            agent_id: id,
            response,
            request_text: "git st".into(),
            request_cursor: "git st".len(),
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    assert_eq!(
        agent.prompt.text(),
        "git st",
        "no accept for two candidates"
    );
    assert!(
        agent.prompt.completion_dropdown_open(),
        "the armed Tab opens the dropdown when its candidates land"
    );
    assert_eq!(agent.prompt.suggestions.dropdown.items.len(), 2);
    assert!(
        !agent.prompt.has_ghost_text(),
        "ghost rendering stays env-gated"
    );
}

/// A response lands on the agent that fetched it, not on the active view.
/// A view switch mid-flight must still deliver the candidates to the agent that armed the Tab (and never to whatever is on screen).
#[test]
fn suggestions_landing_routes_by_agent_id_not_active_view() {
    use crate::views::suggestion_controller::{
        CompletionItemParsed, SuggestResponseParsed, SuggestionSource as ShellSuggestionSource,
    };
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
        agent.prompt.suggestions.enabled = false;
        agent.prompt.textarea.insert_str("git st");
        let _ = agent.handle_prompt_key_for_test(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        agent.pending_effects.clear();
        agent.prompt.suggestions.generation()
    };
    // The user switched away while the fetch was in flight.
    app.active_view = ActiveView::Welcome;

    let response = SuggestResponseParsed {
        ghost: None,
        completions: vec![CompletionItemParsed {
            display: "git status".into(),
            description: String::new(),
            insert_text: "git status".into(),
            source: ShellSuggestionSource::History,
            priority: 10,
            replace_range: Some(0..6),
            token_text: None,
            truncated: false,
        }],
        generation,
    };
    let _ = dispatch(
        Action::TaskComplete(TaskResult::ShellSuggestionsLoaded {
            agent_id: id,
            response,
            request_text: "git st".into(),
            request_cursor: "git st".len(),
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    assert_eq!(
        agent.prompt.suggestions.dropdown.items.len(),
        1,
        "candidates must land on the fetching agent even off-screen"
    );
    assert_eq!(agent.prompt.suggestions.dropdown.request_text, "git st");
}

/// The debounce expiry also routes by the arming agent (the timer carries `agent_id`, just as `ShellSuggestionsLoaded` does).
/// An expiry firing after a view switch still fetches for the arming agent instead of no-oping, or worse, reading another agent's state.
#[test]
fn suggestion_debounce_routes_by_agent_id_not_active_view() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let generation = {
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
        agent.prompt.suggestions.enabled = true;
        agent.prompt.textarea.insert_str("git st");
        agent
            .prompt
            .suggestions
            .text_changed("git st", false, false);
        agent.prompt.suggestions.generation()
    };
    // The user switched away while the timer was running.
    app.active_view = ActiveView::Welcome;

    let effects = dispatch(
        Action::TaskComplete(TaskResult::SuggestionDebounceExpired {
            agent_id: id,
            generation,
        }),
        &mut app,
    );
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::FetchShellSuggestions {
                agent_id: AgentId(0),
                ..
            }
        )),
        "expiry must fetch for the arming agent even off-screen: {effects:?}"
    );
}

mod prompt_history_recording_tests {
    use super::test_app_with_agent;
    use crate::app::actions::Action;
    use crate::app::agent::AgentId;
    use crate::app::dispatch::router::dispatch;

    fn history(app: &crate::app::app_view::AppView) -> Vec<String> {
        app.agents[&AgentId(0)].session.prompt_history.clone()
    }

    #[test]
    fn a_typed_slash_command_lands_in_the_history() {
        let mut app = test_app_with_agent();

        dispatch(
            Action::SendPrompt("/rename payment retries".into()),
            &mut app,
        );

        assert_eq!(history(&app), ["/rename payment retries"]);
    }

    /// A key typed into `/provider` is in no recall list, through the real submit path; ordinary
    /// `/provider` commands are.
    #[test]
    fn a_key_typed_into_provider_stays_out_of_the_history() {
        for typed in [
            "/provider openai sk\x2dproj-pasted0123456789abcdef",
            concat!(
                "/provider gateway https://gw.example/v1 gsk_",
                "pasted0123456789abcdef"
            ),
            "/provider sk\x2dproj-pasted0123456789abcdef",
            "/provider gateway https://gw.example/v1?key=pasted0123456789",
            "/provider gateway https://u:pasted0123456789@gw.example/v1",
            "/provider gateway https://gw.example/v1 hunter2pasted",
            "please /provider openai sk\x2dproj-pasted0123456789abcdef",
        ] {
            let mut app = test_app_with_agent();
            dispatch(Action::SendPrompt(typed.into()), &mut app);
            assert!(history(&app).is_empty(), "{typed}: {:?}", history(&app));
            assert!(
                !app.agents[&AgentId(0)].prompt.text().contains("pasted"),
                "{typed}: and the composer is empty"
            );
        }
        for typed in [
            "/provider",
            "/provider openai gpt-4o",
            "/provider gateway https://gw.example/v1 GW_KEY",
            "/provider vertex google/some-model my-project us-central1",
        ] {
            let mut app = test_app_with_agent();
            dispatch(Action::SendPrompt(typed.into()), &mut app);
            assert_eq!(history(&app), [typed]);
        }
    }

    /// No shape gives these away; the configuration does. What it stores as a credential, and the value of a
    /// variable it names, is refused in every place of the line, not repeated, and in no recall list.
    #[test]
    fn a_secret_the_config_knows_is_refused_and_stays_out_of_the_history() {
        let Some(home) = fuigo_test_support::env::fresh_process_home(
            "app::dispatch::tests::prompt::prompt_history_recording_tests::a_secret_the_config_knows_is_refused_and_stays_out_of_the_history",
        ) else {
            return;
        };
        let _key = crate::test_util::EnvVarGuard::set("CORP_KEY", "0b9d-corp-value");
        let _short = crate::test_util::EnvVarGuard::set("SHORT_KEY", "gpt-4o");
        let path = home.as_path().join("config.toml");
        let text = "[model_providers.corp]\nbase_url = \"https://corp.example/v1\"\nenv_key = \"CORP_KEY\"\n\
                    [model_providers.short]\nbase_url = \"https://short.example/v1\"\nenv_key = \"SHORT_KEY\"\n\
                    [model_providers.held]\nbase_url = \"https://held.example/v1\"\napi_key = \"held-provider-value\"\n\
                    extra_headers = { x-team = \"held-header-value\" }\n\
                    [model.m]\nmodel_provider = \"held\"\napi_key = \"held-model-value\"\n";
        std::fs::write(&path, text).unwrap();
        for secret in [
            "0b9d-corp-value",
            "held-provider-value",
            "held-header-value",
            "held-model-value",
        ] {
            for typed in [
                format!("/provider corp {secret}"),
                format!("/provider {secret}"),
                format!("/provider corp https://corp.example/{secret}"),
            ] {
                let mut app = test_app_with_agent();
                let effects = dispatch(Action::SendPrompt(typed.clone()), &mut app);
                assert!(effects.is_empty(), "{typed}: {effects:?}");
                assert!(history(&app).is_empty(), "{typed}: {:?}", history(&app));
                let shown = format!("{:?}", app.agents[&AgentId(0)].scrollback);
                assert!(!shown.contains(secret), "{typed}: {shown}");
            }
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);

        // Under 8 characters it is no secret worth a refusal: the model of that name is bound.
        let mut app = test_app_with_agent();
        let effects = dispatch(Action::SendPrompt("/provider corp gpt-4o".into()), &mut app);
        assert_eq!(effects.len(), 1, "{effects:?}");
        assert_eq!(history(&app), ["/provider corp gpt-4o"]);
    }

    /// The shell returns prompts it was sent, including ones the local list already holds.
    #[test]
    fn the_fetch_does_not_reorder_what_the_shell_also_knows() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);

        dispatch(Action::SendPrompt("hello".into()), &mut app);
        dispatch(Action::SendBashCommand("ls".into()), &mut app);
        dispatch(Action::SendPrompt("/asim-skill".into()), &mut app);
        dispatch(Action::SendPrompt("/session-info".into()), &mut app);

        dispatch(
            Action::TaskComplete(crate::app::actions::TaskResult::PromptHistoryLoaded {
                agent_id: id,
                prompts: vec!["/asim-skill".to_owned(), "hello".to_owned()],
            }),
            &mut app,
        );

        assert_eq!(
            history(&app),
            ["/session-info", "/asim-skill", "! ls", "hello"]
        );
    }

    #[test]
    fn an_immediate_repeat_collapses_but_an_interleaved_one_does_not() {
        let mut app = test_app_with_agent();

        dispatch(Action::SendPrompt("build it".into()), &mut app);
        dispatch(Action::SendPrompt("build it".into()), &mut app);
        dispatch(Action::SendPrompt("check it".into()), &mut app);
        dispatch(Action::SendPrompt("build it".into()), &mut app);

        assert_eq!(history(&app), ["build it", "check it", "build it"]);
    }

    /// `/notacommand` reaches the command recorder and then the prompt recorder.
    #[test]
    fn an_unknown_command_is_recorded_once() {
        let mut app = test_app_with_agent();

        dispatch(Action::SendPrompt("/notacommand".into()), &mut app);

        assert_eq!(history(&app), ["/notacommand"]);
    }

    /// Bash, slash and note entries never reach the shell. The local list is their only copy.
    #[test]
    fn a_late_history_fetch_keeps_what_only_the_client_knows() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);

        dispatch(Action::SendBashCommand("git status".into()), &mut app);
        dispatch(
            Action::SendPrompt("/rename payment retries".into()),
            &mut app,
        );

        dispatch(
            Action::TaskComplete(crate::app::actions::TaskResult::PromptHistoryLoaded {
                agent_id: id,
                prompts: vec!["git status".to_owned(), "fetched from the shell".to_owned()],
            }),
            &mut app,
        );

        let after = history(&app);
        assert!(
            after.contains(&"! git status".to_owned()),
            "the bash command survived the fetch: {after:?}"
        );
        assert!(
            !after.contains(&"git status".to_owned()),
            "the shell stores bash bare, so its copy must not double the prefixed one: {after:?}"
        );
        assert!(
            after.contains(&"/rename payment retries".to_owned()),
            "the slash command survived the fetch: {after:?}"
        );
        assert!(
            after.contains(&"fetched from the shell".to_owned()),
            "the fetched history is still merged in: {after:?}"
        );
    }

    /// Storing the `#` would recall a prompt opening `# Context` as a note.
    #[test]
    fn a_remember_note_is_recorded_as_plain_text() {
        let mut app = test_app_with_agent();
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .session
            .tracker
            .set_memory_enabled_for_test(Some(true));

        dispatch(
            Action::SendRememberNote("deploys need the staging flag".into()),
            &mut app,
        );

        assert_eq!(history(&app), ["deploys need the staging flag"]);
    }

    /// The cache is a hint, never a gate, in either direction. Whether the shell said memory is on, off or nothing, the
    /// note reaches the review modal and the save is sent to the shell, which decides at write time. Off only adds a notice.
    #[test]
    fn a_remember_note_always_reaches_the_shell_whatever_the_cache_says() {
        for state in [Some(true), Some(false), None] {
            for note_via in ["#", "/remember"] {
                let mut app = test_app_with_agent();
                let id = AgentId(0);
                {
                    let agent = app.agents.get_mut(&id).unwrap();
                    agent.session.tracker.set_memory_enabled_for_test(state);
                    agent.session.session_id =
                        Some(agent_client_protocol::SessionId::new("s-note"));
                }
                let before = app.agents.get(&id).unwrap().scrollback.len();
                let action = if note_via == "#" {
                    Action::SendRememberNote("deploys need the staging flag".into())
                } else {
                    Action::SendPrompt("/remember deploys need the staging flag".into())
                };
                dispatch(action, &mut app);
                let agent = app.agents.get(&id).unwrap();
                assert!(
                    agent.active_modal.is_some(),
                    "{state:?}/{note_via}: the modal opens"
                );
                if state == Some(false) {
                    assert!(
                        agent.scrollback.len() > before,
                        "{state:?}/{note_via}: a notice is shown"
                    );
                }

                let effects = dispatch(Action::SaveRememberNoteFromModal, &mut app);

                assert!(
                    effects.iter().any(|e| matches!(
                        e,
                        crate::app::actions::Effect::SaveMemoryNote { session_id, text, .. }
                            if session_id.0.as_ref() == "s-note" && text == "deploys need the staging flag"
                    )),
                    "{state:?}/{note_via}: the save is sent to the shell with the session id"
                );
            }
        }
    }

    /// The multi-client case, pager half: a stale `Some(true)` (another client has since turned memory off) and a stale
    /// `Some(false)` (another client has turned it on) both still send the save. The shell's refusal, or write, is the
    /// outcome (e2e `a_memory_note_is_decided_by_the_shell_at_write_time`, which saves after `/memory off` and `/memory on`).
    #[test]
    fn a_stale_cache_in_either_direction_does_not_change_what_the_pager_sends() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        app.agents.get_mut(&id).unwrap().session.session_id =
            Some(agent_client_protocol::SessionId::new("s-note"));
        // Open a fresh modal while the cache says on, change the cache (the other client acted), then save THAT modal
        for (i, stale) in [Some(true), Some(false), None].into_iter().enumerate() {
            let note = format!("note {i}");
            app.agents
                .get_mut(&id)
                .unwrap()
                .session
                .tracker
                .set_memory_enabled_for_test(Some(true));
            dispatch(Action::SendRememberNote(note.clone()), &mut app);
            assert!(
                app.agents.get(&id).unwrap().active_modal.is_some(),
                "modal {i} opened"
            );
            app.agents
                .get_mut(&id)
                .unwrap()
                .session
                .tracker
                .set_memory_enabled_for_test(stale);

            let effects = dispatch(Action::SaveRememberNoteFromModal, &mut app);

            assert!(
                effects.iter().any(|e| matches!(
                    e,
                    crate::app::actions::Effect::SaveMemoryNote { text, .. } if *text == note
                )),
                "{stale:?}: the modal's own note is sent"
            );
        }
    }

    /// No session id, nothing to ask: the note is refused with a message rather than written locally.
    #[test]
    fn the_modal_save_without_a_session_is_refused() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        app.agents.get_mut(&id).unwrap().session.session_id = None;
        dispatch(
            Action::SendRememberNote("deploys need the staging flag".into()),
            &mut app,
        );
        let effects = dispatch(Action::SaveRememberNoteFromModal, &mut app);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, crate::app::actions::Effect::SaveMemoryNote { .. }))
        );
    }

    #[test]
    fn a_refused_remember_note_records_nothing() {
        let mut app = test_app_with_agent();

        dispatch(Action::SendRememberNote("   ".into()), &mut app);

        assert!(history(&app).is_empty());
    }

    /// A stashed draft is not history. Only the send that follows puts a row in the recall list.
    #[test]
    fn stashing_a_draft_adds_no_history_row() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.prompt.set_text("first draft");
            agent.stash_prompt_draft(crate::app::agent_view::StashCause::ClearedDraft);
            agent.prompt.set_text("second draft");
            agent.stash_prompt_draft(crate::app::agent_view::StashCause::ClearedDraft);
        }
        assert!(history(&app).is_empty());

        dispatch(Action::SendPrompt("a real send".into()), &mut app);

        assert_eq!(history(&app), ["a real send"]);
    }

    /// `/remember foo` runs the command recorder and then `SendRememberNote(foo)`.
    #[test]
    fn a_slash_remember_records_only_the_typed_command() {
        let mut app = test_app_with_agent();

        dispatch(
            Action::SendPrompt("/remember deploys need the staging flag".into()),
            &mut app,
        );

        assert_eq!(history(&app), ["/remember deploys need the staging flag"]);
    }
}

mod prompt_stash_dispatch_tests {
    use super::test_app_with_agent;
    use crate::app::actions::Action;
    use crate::app::agent::AgentId;
    use crate::app::agent_view::StashCause;
    use crate::app::dispatch::router::dispatch;

    /// Esc-Esc clear hands the draft to the stash rather than dropping it. Ranking and restore behavior lives in `agent_view::prompt_stash`.
    #[test]
    fn clear_prompt_stashes_the_cleared_draft() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        app.agents
            .get_mut(&id)
            .unwrap()
            .prompt
            .set_text("cleared draft");

        let effects = dispatch(Action::ClearPrompt, &mut app);

        assert!(effects.is_empty());
        let agent = app.agents.get(&id).unwrap();
        assert_eq!(agent.prompt.text(), "", "composer must be cleared");
        let stash = agent.prompt_stash.as_ref().expect("draft was stashed");
        assert_eq!(stash.prompt.text, "cleared draft");
        assert_eq!(stash.cause, StashCause::ClearedDraft);
    }

    /// A cleared `!` draft lands in the slot with its shell mode and nowhere else: it was never sent.
    #[test]
    fn clearing_a_shell_draft_stashes_it_and_records_no_history() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;
            agent.prompt.set_text("git status");
        }

        dispatch(Action::ClearPrompt, &mut app);

        let agent = app.agents.get(&id).unwrap();
        assert!(agent.combined_prompt_history().is_empty());
        let stash = agent.prompt_stash.as_ref().expect("draft was stashed");
        assert_eq!(stash.prompt.text, "git status");
        assert_eq!(
            stash.input_mode,
            crate::app::agent_view::PromptInputMode::Bash
        );
    }

    #[test]
    fn clear_prompt_on_empty_composer_stashes_nothing() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);

        dispatch(Action::ClearPrompt, &mut app);

        assert!(app.agents.get(&id).unwrap().prompt_stash.is_none());
    }

    #[test]
    fn chord_stashed_draft_auto_restores_after_next_send() {
        // Both sends consume the composer, so both hand the draft back.
        let sends = [
            Action::SendPrompt("quick side question".into()),
            Action::SendBashCommand("git status".into()),
        ];

        for send in sends {
            let label = format!("{send:?}");
            let mut app = test_app_with_agent();
            let id = AgentId(0);
            {
                let agent = app.agents.get_mut(&id).unwrap();
                agent.prompt.set_text("stashed thought");
                agent.stash_prompt_draft(StashCause::Chord);
            }

            dispatch(send, &mut app);

            let agent = app.agents.get(&id).unwrap();
            assert_eq!(
                agent.prompt.text(),
                "stashed thought",
                "{label} must restore the stash"
            );
            assert!(agent.prompt_stash.is_none(), "{label} left the slot full");
        }
    }

    /// `SendPromptNow` also force-sends a queued row, which never touched the composer.
    /// Only the caller that consumed the draft reports it, so the queued-row case must leave the stash alone.
    #[test]
    fn a_queued_row_send_now_leaves_the_stash_alone() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.prompt.set_text("stashed thought");
            agent.stash_prompt_draft(StashCause::Chord);
        }

        dispatch(
            Action::SendPromptNow {
                text: "a queued row".into(),
                images: vec![],
                chip_elements: Vec::new(),
                image_notice: None,
            },
            &mut app,
        );

        let agent = app.agents.get(&id).unwrap();
        assert_eq!(agent.prompt.text(), "", "the composer was never the source");
        assert!(agent.prompt_stash.is_some(), "the stash must stay put");
    }

    /// A `#` note with no text is refused, so it never consumed a draft and must not hand the stash back.
    /// The marker has to sit after the guard, not before it.
    #[test]
    fn a_rejected_remember_note_does_not_restore_the_stash() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.prompt.set_text("stashed thought");
            agent.stash_prompt_draft(StashCause::Chord);
        }

        dispatch(Action::SendRememberNote("   ".into()), &mut app);

        let agent = app.agents.get(&id).unwrap();
        assert_eq!(agent.prompt.text(), "", "the refused note restores nothing");
        assert!(agent.prompt_stash.is_some(), "the stash must stay put");
    }

    /// A handler that rejects the action never consumed the draft, so the stash must stay put.
    #[test]
    fn a_rejected_send_does_not_restore_the_stash() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        {
            let agent = app.agents.get_mut(&id).unwrap();
            agent.prompt.set_text("stashed thought");
            agent.stash_prompt_draft(StashCause::Chord);
            agent.prompt.set_text("never sent");
        }
        app.reconnect_pending = true;

        dispatch(Action::SendPrompt("never sent".into()), &mut app);

        let agent = app.agents.get(&id).unwrap();
        assert_eq!(
            agent.prompt.text(),
            "never sent",
            "the draft is still unsent"
        );
        assert!(
            agent.prompt_stash.is_some(),
            "a refused send must not hand the stash back"
        );
    }

    /// An Esc-Esc-cleared draft is a discard: it must NOT bounce back after the next send. Chord pop and history browse remain its recovery paths.
    #[test]
    fn esc_cleared_draft_does_not_auto_restore_after_send() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        app.agents
            .get_mut(&id)
            .unwrap()
            .prompt
            .set_text("discarded draft");

        dispatch(Action::ClearPrompt, &mut app);
        dispatch(Action::SendPrompt("next prompt".into()), &mut app);

        let agent = app.agents.get(&id).unwrap();
        assert_eq!(agent.prompt.text(), "", "discarded draft must stay stashed");
        assert!(agent.prompt_stash.is_some());
    }

    /// Auto-restore never overwrites composer state the user already touched.
    #[test]
    fn auto_restore_declines_on_a_non_empty_or_moded_composer() {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        let agent = app.agents.get_mut(&id).unwrap();
        agent.prompt.set_text("stashed thought");
        agent.stash_prompt_draft(StashCause::Chord);

        agent.prompt.set_text("already typing");

        agent.auto_restore_stash_after_send();

        assert_eq!(agent.prompt.text(), "already typing");
        assert!(agent.prompt_stash.is_some());

        agent.prompt.set_text("");
        agent.prompt_input_mode = crate::app::agent_view::PromptInputMode::Bash;

        agent.auto_restore_stash_after_send();

        assert_eq!(
            agent.prompt.text(),
            "",
            "moded composer must not be overwritten"
        );
        assert!(agent.prompt_stash.is_some());
    }
}

// ---- Image notices: a send must say when a placeholder has no image behind it, or an image could not be read ----

fn image_toast(app: &AppView, id: AgentId) -> Option<String> {
    app.agents
        .get(&id)
        .and_then(|agent| agent.toast.as_ref().map(|(message, _)| message.clone()))
}

/// `[Image #1]` text with no record behind it goes out as plain text; the user is told once.
#[test]
fn unbound_image_placeholder_send_shows_a_notice() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    if let Some(agent) = app.agents.get_mut(&id) {
        agent.prompt.set_text("see [Image #1]");
    }

    dispatch(Action::SendPrompt("see [Image #1]".into()), &mut app);

    assert_eq!(
        image_toast(&app, id).as_deref(),
        Some("Image #1 not attached — placeholder sent as text")
    );
    assert!(
        app.pending_image_notices.is_empty(),
        "flushed when the dispatch ends"
    );
}

/// Minimal mode renders no toasts: the notice lands in the transcript instead.
#[test]
fn minimal_mode_image_notice_goes_to_scrollback() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.screen_mode = crate::app::ScreenMode::Minimal;
    if let Some(agent) = app.agents.get_mut(&id) {
        agent.prompt.set_text("see [Image #1]");
    }

    dispatch(Action::SendPrompt("see [Image #1]".into()), &mut app);

    assert!(
        image_toast(&app, id).is_none(),
        "minimal mode must not rely on a toast"
    );
    assert_eq!(
        last_system_text(&app, id),
        "Image #1 not attached — placeholder sent as text"
    );
}

/// A queued image whose file vanished sends without its block and tells the user which one.
#[test]
fn unreadable_queued_image_shows_a_notice_on_drain() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    enqueue_local(&mut app, id, "look at [Image #2]");
    if let Some(row) = app
        .agents
        .get_mut(&id)
        .and_then(|agent| agent.session.pending_prompts.back_mut())
    {
        let mut image = crate::app::agent_view::test_fixtures::test_pasted_image();
        image.display_number = 2;
        image.encoded_bytes = None;
        image.session_image_path = Some(dir.path().join("gone.png"));
        row.images = vec![image];
    }

    let effects = {
        let agent = app.agents.get_mut(&id).unwrap();
        crate::app::dispatch::queue::maybe_drain_queue(agent, &mut app.pending_image_notices)
            .effects
    };

    assert!(
        matches!(effects.as_slice(), [Effect::SendPromptBlocks { .. }]),
        "the prompt still sends, got {effects:?}"
    );
    assert_eq!(
        app.pending_image_notices,
        vec!["Image #2 couldn't be read — not sent".to_owned()]
    );
    assert!(app.flush_image_notices_if_root());
    assert_eq!(
        image_toast(&app, id).as_deref(),
        Some("Image #2 couldn't be read — not sent")
    );
}

/// A nested dispatch leaves the notices to the outermost one, so one submission is one message.
#[test]
fn nested_dispatch_defers_the_image_notice_to_the_outermost() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.dispatch_depth = 1;
    app.pending_image_notices
        .push("Image #1 not attached — placeholder sent as text".to_owned());

    assert!(
        !app.flush_image_notices_if_root(),
        "an outer dispatch is still running"
    );
    assert_eq!(app.pending_image_notices.len(), 1);

    app.dispatch_depth = 0;
    assert!(app.flush_image_notices_if_root());
    assert!(app.pending_image_notices.is_empty());
    assert_eq!(
        image_toast(&app, id).as_deref(),
        Some("Image #1 not attached — placeholder sent as text")
    );
}

/// The dashboard popup can raise a send-now while the dashboard, not a session, is on screen. The send
/// bails; the carried notice still reaches the visible surface.
#[test]
fn send_now_from_dashboard_view_still_flushes_image_notice() {
    let mut app = test_app_with_agent();
    app.active_view = ActiveView::AgentDashboard;
    crate::app::dispatch::dashboard::ensure_dashboard_state(&mut app);

    let effects = dispatch(
        Action::SendPromptNow {
            text: "see [Image #1]".into(),
            images: vec![],
            chip_elements: Vec::new(),
            image_notice: Some("Image #1 not attached — placeholder sent as text".into()),
        },
        &mut app,
    );

    assert!(
        effects.is_empty(),
        "no session view: the send bails, got {effects:?}"
    );
    assert_eq!(
        app.dashboard
            .as_ref()
            .and_then(|d| d.error_toast.as_deref()),
        Some("Image #1 not attached — placeholder sent as text")
    );
}

/// A send-now carries the unbound-placeholder notice the composer raised.
#[test]
fn composer_send_now_carries_the_unbound_placeholder_notice() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    if let Some(agent) = app.agents.get_mut(&id) {
        agent.session.state = AgentState::TurnRunning;
        agent.prompt.set_text("steer [Image #3]");
    }
    let action = app.agents.get_mut(&id).and_then(|agent| {
        agent.resume_deferred_send(crate::app::agent_view::AgentDeferredSend::Interject)
    });
    let Some(Action::SendPromptNow { image_notice, .. }) = action else {
        panic!("expected a SendPromptNow action, got {action:?}");
    };
    assert_eq!(
        image_notice.as_deref(),
        Some("Image #3 not attached — placeholder sent as text")
    );
}

// ---- Attached images that a command or skill cannot carry are dropped with a notice, not silently ----

fn compose_with_image(app: &mut AppView, id: AgentId, text: &str) {
    let agent = app.agents.get_mut(&id).unwrap();
    agent.prompt.set_text(text);
    let end = agent.prompt.text().len();
    agent.prompt.set_cursor(end);
    agent
        .prompt
        .insert_image(crate::app::agent_view::test_fixtures::test_pasted_image())
        .expect("chip");
}

/// `/compact` takes text only: an attached image used to vanish without a word.
#[test]
fn compact_with_an_attached_image_says_the_image_was_removed() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    compose_with_image(&mut app, id, "/compact keep the plan ");
    let composed = app.agents[&id].prompt.text().to_string();

    dispatch(Action::SendPrompt(composed), &mut app);

    assert_eq!(
        image_toast(&app, id).as_deref(),
        Some("Images removed (commands take text only)")
    );
}

/// Minimal mode renders no toast: the same notice lands in the transcript.
#[test]
fn compact_with_an_attached_image_in_minimal_mode_writes_a_transcript_line() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.screen_mode = crate::app::ScreenMode::Minimal;
    compose_with_image(&mut app, id, "/compact keep the plan ");
    let composed = app.agents[&id].prompt.text().to_string();

    dispatch(Action::SendPrompt(composed), &mut app);

    assert!(image_toast(&app, id).is_none());
    assert_eq!(
        last_system_text(&app, id),
        "Images removed (commands take text only)"
    );
}

/// A skill prompt rides `wire_blocks` and drops prompt images; the notice must reach minimal mode too.
#[test]
fn skill_prompt_drops_images_with_a_notice_queued_for_both_modes() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    enqueue_local(&mut app, id, "run the skill");
    compose_with_image(&mut app, id, "run the skill ");
    let agent = app.agents.get_mut(&id).unwrap();
    agent
        .session
        .pending_prompts
        .back_mut()
        .unwrap()
        .wire_blocks = Some(Vec::new());

    crate::app::dispatch::queue::drain_prompt_state_to_last_queued(
        agent,
        &mut app.pending_image_notices,
    );

    assert_eq!(
        app.pending_image_notices,
        vec!["Images removed (skill prompt)".to_owned()]
    );
    assert!(app.flush_image_notices_if_root());
    assert_eq!(
        image_toast(&app, id).as_deref(),
        Some("Images removed (skill prompt)")
    );
    assert!(
        app.agents[&id]
            .session
            .pending_prompts
            .back()
            .unwrap()
            .images
            .is_empty()
    );
}

// Pasted images across Send Now, cancel and `/rewind`.

/// Type `text` into the composer with image #1 attached (chipped on its `[Image #1]` text).
fn compose_with_image_1(agent: &mut AgentView, text: &str) {
    let mut img = crate::app::agent_view::test_fixtures::test_pasted_image();
    img.display_number = 1;
    agent.prompt.set_text(text);
    agent.prompt.set_images(vec![img]);
}

fn image_chip_ranges(agent: &AgentView) -> Vec<std::ops::Range<usize>> {
    agent
        .prompt
        .textarea
        .elements()
        .iter()
        .filter(|e| e.kind == crate::views::prompt_widget::KIND_IMAGE)
        .map(|e| e.range.clone())
        .collect()
}

/// Composer Send Now payload, read the way the send-now chord reads it.
fn send_now_from_composer(app: &mut AppView, id: AgentId, typed: &str) -> (String, Vec<Effect>) {
    let agent = app.agents.get_mut(&id).unwrap();
    compose_with_image_1(agent, typed);
    let (text, images, chip_elements) = agent.prompt.drain_send_now_payload();
    agent.prompt.set_text("");
    let effects = dispatch(
        Action::SendPromptNow {
            text: text.clone().into(),
            images,
            chip_elements,
            image_notice: None,
        },
        app,
    );
    (text, effects)
}

/// Send Now with an image, then Ctrl+C before the turn's first activity: the text, the image and its chip come back.
#[test]
fn send_now_image_and_chip_come_back_on_cancel() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);

    let (text, effects) = send_now_from_composer(&mut app, id, "  look at [Image #1]  ");
    assert_eq!(
        text, "look at [Image #1]",
        "the payload is the trimmed text"
    );
    let prompt_id = match effects.as_slice() {
        [Effect::SendPromptNow { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("expected SendPromptNow effect, got {other:?}"),
    };
    let agent = app.agents.get_mut(&id).unwrap();
    assert!(agent.pending_prompt_payloads.contains_key(&prompt_id));
    crate::app::dispatch::queue::apply_turn_start_shim(
        agent,
        prompt_id,
        Some(text.clone().into()),
        "prompt",
        None,
    );
    assert!(
        agent.pending_prompt_payloads.is_empty(),
        "the adoption takes the payload"
    );

    let _ = dispatch(Action::CancelTurn, &mut app);

    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), text);
    assert_eq!(agent.prompt.images.len(), 1, "the image comes back");
    assert_eq!(
        image_chip_ranges(agent),
        vec![8..18],
        "with its chip on `[Image #1]`"
    );
}

/// A text-only Send Now cancels back to plain text, as before.
#[test]
fn send_now_without_images_cancels_to_plain_text() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    let effects = dispatch(
        Action::SendPromptNow {
            text: "just words".into(),
            images: vec![],
            chip_elements: Vec::new(),
            image_notice: None,
        },
        &mut app,
    );
    let prompt_id = match effects.as_slice() {
        [Effect::SendPromptNow { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("expected SendPromptNow effect, got {other:?}"),
    };
    let agent = app.agents.get_mut(&id).unwrap();
    assert!(
        agent.pending_prompt_payloads.is_empty(),
        "nothing to keep for a text-only send"
    );
    crate::app::dispatch::queue::apply_turn_start_shim(
        agent,
        prompt_id,
        Some("just words".into()),
        "prompt",
        None,
    );
    let _ = dispatch(Action::CancelTurn, &mut app);
    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), "just words");
    assert!(agent.prompt.images.is_empty());
    assert!(agent.prompt.textarea.elements().is_empty());
}

/// A Send Now that fails on the wire requeues the typed text with its image and chip, not just the wire blocks.
#[test]
fn failed_send_now_requeues_image_with_its_chip() {
    use agent_client_protocol as acp;

    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    let (text, effects) = send_now_from_composer(&mut app, id, "look at [Image #1]");
    let (prompt_id, blocks) = match effects.as_slice() {
        [
            Effect::SendPromptNow {
                prompt_id, blocks, ..
            },
        ] => (prompt_id.clone(), blocks.clone()),
        other => panic!("expected SendPromptNow effect, got {other:?}"),
    };
    let _ = dispatch(
        Action::TaskComplete(TaskResult::SendPromptNowFailed {
            agent_id: id,
            session_id: acp::SessionId::new("test-session"),
            prompt_id,
            error: "transport closed".into(),
            http_status: None,
            verdicts: None,
            blocks: Some(blocks),
        }),
        &mut app,
    );

    let agent = &app.agents[&id];
    let row = agent.session.pending_prompts.front().expect("requeued");
    assert_eq!(row.text.text, text);
    assert_eq!(row.images.len(), 1, "the image is requeued");
    assert!(
        row.chip_elements
            .iter()
            .any(|c| c.kind == crate::views::prompt_widget::KIND_IMAGE && c.range == (8..18)),
        "with its chip: {:?}",
        row.chip_elements
    );
    assert!(
        row.wire_blocks.is_none(),
        "the drain rebuilds the blocks from the same payload"
    );
    assert!(agent.pending_prompt_payloads.is_empty());
}

fn rewind_to(app: &mut AppView, id: AgentId, target: usize, prompt_text: &str) {
    dispatch(
        Action::TaskComplete(TaskResult::RewindExecuteComplete {
            agent_id: id,
            response: crate::views::rewind::RewindResponse {
                success: true,
                target_prompt_index: target,
                reverted_files: vec![],
                clean_files: vec![],
                conflicts: vec![],
                error: None,
                mode: Some("conversation_only".into()),
                prompt_text: Some(prompt_text.into()),
                context_tokens: None,
                not_restored: vec![],
                head_moved: None,
                unchecked: vec![],
                deleted_files: vec![],
                undo_available: false,
                no_undo: vec![],
            },
        }),
        app,
    );
}

fn end_turn(app: &mut AppView, id: AgentId) {
    dispatch(
        Action::TaskComplete(TaskResult::PromptResponse {
            agent_id: id,
            result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            http_status: None,
            verdicts: None,
            prompt_id: None,
        }),
        app,
    );
}

/// `/rewind` to a prompt that was sent with an image puts the image and its chip back in the composer.
#[test]
fn rewind_to_prompt_with_image_restores_image_and_chip() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    compose_with_image_1(app.agents.get_mut(&id).unwrap(), "look at [Image #1]");
    dispatch(Action::SendPrompt("look at [Image #1]".into()), &mut app);
    end_turn(&mut app, id);
    dispatch(Action::SendPrompt("later".into()), &mut app);
    end_turn(&mut app, id);

    rewind_to(&mut app, id, 0, "look at [Image #1]");

    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), "look at [Image #1]");
    assert_eq!(agent.prompt.images.len(), 1, "the image comes back");
    assert_eq!(image_chip_ranges(agent), vec![8..18]);
}

/// `/rewind` to a text-only prompt is unchanged: text only, no image records.
#[test]
fn rewind_to_prompt_without_image_is_text_only() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    compose_with_image_1(app.agents.get_mut(&id).unwrap(), "look at [Image #1]");
    dispatch(Action::SendPrompt("look at [Image #1]".into()), &mut app);
    end_turn(&mut app, id);
    dispatch(Action::SendPrompt("plain words".into()), &mut app);
    end_turn(&mut app, id);

    rewind_to(&mut app, id, 1, "plain words");

    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), "plain words");
    assert!(agent.prompt.images.is_empty());
    assert!(agent.prompt.textarea.elements().is_empty());
}

// Sent vs typed-only `[Image #N]` placeholders in the transcript.

fn user_block_by_id(
    agent: &AgentView,
    id: crate::scrollback::EntryId,
) -> crate::scrollback::blocks::UserPromptBlock {
    let idx = agent.scrollback.index_of_id(id).expect("block present");
    match &agent.scrollback.entry(idx).unwrap().block {
        RenderBlock::UserPrompt(ub) => ub.clone(),
        other => panic!("expected a user prompt, got {other:?}"),
    }
}

/// Live send: the attached image #1 is marked sent; the typed-only `[Image #2]` is not.
#[test]
fn live_send_marks_attached_image_sent_and_typed_only_unsent() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let text = "see [Image #1] and [Image #2]";
    compose_with_image_1(app.agents.get_mut(&id).unwrap(), text);
    dispatch(Action::SendPrompt(text.into()), &mut app);

    let agent = &app.agents[&id];
    let entry = agent
        .session
        .in_flight_prompt
        .as_ref()
        .unwrap()
        .scrollback_entry;
    let block = user_block_by_id(agent, entry);
    assert_eq!(block.text, text);
    assert_eq!(block.sent_image_numbers, vec![1]);
    assert_eq!(block.unsent_image_ranges(), vec![19..29]);
}

/// A text-only prompt naming a placeholder sends no image: the placeholder is unsent.
#[test]
fn live_send_without_image_leaves_placeholder_unsent() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("just [Image #4]".into()), &mut app);
    let agent = &app.agents[&id];
    let entry = agent
        .session
        .in_flight_prompt
        .as_ref()
        .unwrap()
        .scrollback_entry;
    let block = user_block_by_id(agent, entry);
    assert!(block.sent_image_numbers.is_empty());
    assert_eq!(block.unsent_image_ranges(), vec![5..15]);
}

/// Send Now: the painted block is marked at dispatch, and the turn-start adoption keeps that state.
#[test]
fn send_now_marks_sent_image_on_its_block() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    // The running turn has output on screen, so Send Now paints its own block at dispatch
    app.agents.get_mut(&id).unwrap().front_message_committed = true;
    let (text, effects) = send_now_from_composer(&mut app, id, "see [Image #1] and [Image #2]");
    let prompt_id = match effects.as_slice() {
        [Effect::SendPromptNow { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("expected SendPromptNow effect, got {other:?}"),
    };
    let agent = app.agents.get_mut(&id).unwrap();
    let (entry, _) = agent.send_now_painted_blocks[&prompt_id];
    let block = user_block_by_id(agent, entry);
    assert_eq!(block.sent_image_numbers, vec![1]);
    assert_eq!(block.unsent_image_ranges(), vec![19..29]);

    crate::app::dispatch::queue::apply_turn_start_shim(
        agent,
        prompt_id,
        Some(text.into()),
        "prompt",
        None,
    );
    let adopted = agent
        .session
        .in_flight_prompt
        .as_ref()
        .unwrap()
        .scrollback_entry;
    assert_eq!(adopted, entry, "the adoption reuses the painted block");
    assert_eq!(user_block_by_id(agent, adopted).sent_image_numbers, vec![1]);
}

/// Send Now with no dispatch paint (the running turn has no output on screen yet, no goal): the block the turn-start
/// adoption paints is marked from the images actually sent, so a sent `[Image #1]` never shows struck, even before the echo.
#[test]
fn send_now_block_painted_at_adoption_shows_sent_image_as_sent() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    dispatch(Action::SendPrompt("first".into()), &mut app);
    let (text, effects) = send_now_from_composer(&mut app, id, "see [Image #1] and [Image #2]");
    let prompt_id = match effects.as_slice() {
        [Effect::SendPromptNow { prompt_id, .. }] => prompt_id.clone(),
        other => panic!("expected SendPromptNow effect, got {other:?}"),
    };
    let agent = app.agents.get_mut(&id).unwrap();
    assert!(
        !agent.send_now_painted_blocks.contains_key(&prompt_id),
        "no block is painted at dispatch on this path"
    );

    crate::app::dispatch::queue::apply_turn_start_shim(
        agent,
        prompt_id,
        Some(text.clone().into()),
        "prompt",
        None,
    );
    let adopted = agent
        .session
        .in_flight_prompt
        .as_ref()
        .unwrap()
        .scrollback_entry;
    let block = user_block_by_id(agent, adopted);
    assert_eq!(block.text, text);
    assert_eq!(
        block.sent_image_numbers,
        vec![1],
        "marked as painted, before any echo"
    );
    assert_eq!(
        block.unsent_image_ranges(),
        vec![19..29],
        "only the typed-only `[Image #2]` is struck"
    );
}

// `/rewind` on a resumed session: the prompt images come from the stored session.

/// Replay one stored prompt (`text`, then its image blocks) and the agent reply into `agent`, as `session/load` does.
fn replay_prompt(agent: &mut AgentView, text: &str, images: Vec<acp::ImageContent>) {
    let replay = crate::acp::meta::NotificationMeta {
        is_replay: true,
        ..Default::default()
    };
    let mut updates = vec![acp::SessionUpdate::UserMessageChunk(
        acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
            text.to_string(),
        ))),
    )];
    updates.extend(images.into_iter().map(|img| {
        acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Image(img)))
    }));
    updates.push(acp::SessionUpdate::AgentMessageChunk(
        acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
            "ok".to_string(),
        ))),
    ));
    for update in updates {
        agent
            .session
            .tracker
            .handle_update(update, &replay, &mut agent.scrollback);
    }
    agent.session.tracker.finish_turn(&mut agent.scrollback);
}

/// A stored user-message image block: inline bytes (base64), an optional `file://` uri, and its `[Image #N]` number.
fn stored_image(data: &str, uri: Option<String>, display_number: usize) -> acp::ImageContent {
    let mut meta = acp::Meta::new();
    meta.insert(
        "fuigo.dev/imageDisplayNumber".to_owned(),
        serde_json::json!(display_number),
    );
    acp::ImageContent::new(data, "image/png")
        .uri(uri)
        .meta(Some(meta))
}

/// A real PNG, base64-encoded as a stored image block carries it.
fn stored_png(width: u32, height: u32) -> (Vec<u8>, String) {
    use base64::Engine as _;
    let img: image::ImageBuffer<image::Rgba<u8>, Vec<u8>> =
        image::ImageBuffer::from_pixel(width, height, image::Rgba([128, 64, 32, 255]));
    let mut buf = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut buf), image::ImageFormat::Png)
        .unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&buf);
    (buf, b64)
}

/// Resume, then `/rewind` to a prompt sent with an image: the stored image comes back attached, with its chip.
/// The stored inline bytes are what come back even when the block's session file was since replaced (same length).
/// A text-only prompt of the same resumed session still rewinds to text only.
#[test]
fn rewind_after_resume_restores_the_stored_image() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (png, b64) = stored_png(16, 12);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("image-1.png");
    let mut replaced = png.clone();
    replaced[png.len() - 20] ^= 0xff;
    std::fs::write(&file, &replaced).unwrap();
    let agent = app.agents.get_mut(&id).unwrap();
    replay_prompt(
        agent,
        "look at [Image #1]",
        vec![stored_image(
            &b64,
            Some(format!("file://{}", file.display())),
            1,
        )],
    );
    replay_prompt(agent, "plain words", vec![]);
    replay_prompt(agent, "later", vec![]);
    assert!(
        agent.sent_prompt_attachments.is_empty(),
        "nothing recorded live: a resumed session"
    );

    rewind_to(&mut app, id, 1, "plain words");
    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), "plain words");
    assert!(
        agent.prompt.images.is_empty(),
        "text-only prompts are unchanged"
    );
    assert!(agent.prompt.textarea.elements().is_empty());

    rewind_to(&mut app, id, 0, "look at [Image #1]");
    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), "look at [Image #1]");
    assert_eq!(agent.prompt.images.len(), 1, "the stored image comes back");
    let img = &agent.prompt.images[0];
    assert_eq!(img.display_number, 1);
    assert_eq!(
        img.encoded_bytes.as_deref(),
        Some(png.as_slice()),
        "the stored bytes, never the file"
    );
    assert!(img.session_image_path.is_none() && img.source_path.is_none());
    assert_eq!(image_chip_ranges(agent), vec![8..18]);
    let toast = agent
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .unwrap_or_default();
    assert!(!toast.contains("not re-attached"), "{toast}");
}

/// A stored block with no inline bytes that names an external file (a crafted session): the file is never read or
/// attached; the text comes back and the rewind says the image was not re-attached, instead of a silent `[Image #1]`.
#[test]
fn rewind_after_resume_says_when_the_image_is_gone() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let dir = tempfile::tempdir().unwrap();
    let external = dir.path().join("secret.png");
    std::fs::write(&external, stored_png(20, 20).0).unwrap();
    let agent = app.agents.get_mut(&id).unwrap();
    replay_prompt(
        agent,
        "look at [Image #1]",
        vec![stored_image(
            "",
            Some(format!("file://{}", external.display())),
            1,
        )],
    );
    replay_prompt(agent, "later", vec![]);

    rewind_to(&mut app, id, 0, "look at [Image #1]");
    let agent = &app.agents[&id];
    assert_eq!(agent.prompt.text(), "look at [Image #1]");
    assert!(
        agent.prompt.images.is_empty(),
        "the named file is never attached"
    );
    let toast = agent
        .toast
        .as_ref()
        .map(|(s, _)| s.clone())
        .unwrap_or_default();
    assert!(
        toast.contains("Image #1 is no longer available and was not re-attached"),
        "{toast}"
    );
}
