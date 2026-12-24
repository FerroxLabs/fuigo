//! Tests for voice mode enable, toggle, and stop dispatchers.

use super::*;

/// Plan mode must not gate voice.
/// Typing `/voice` and Enter through the real input path (prompt keys, then the slash registry, then dispatch) starts recording.
/// With `plan_mode_active` set it behaves exactly like normal mode.
#[test]
fn voice_slash_submit_starts_recording_in_plan_mode() {
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    // The production reveal path flips the flag AND the `/voice` visibility in each slash registry together
    app.apply_voice_mode_enabled(true);
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.plan_mode_active = true;
    agent.set_active_pane(crate::views::agent::ActivePane::Prompt, false);

    for ch in "/voice".chars() {
        app.handle_input(&Event::Key(KeyEvent::new(
            KeyCode::Char(ch),
            KeyModifiers::NONE,
        )));
    }
    let out = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    let InputOutcome::Action(action) = out else {
        panic!("Enter on /voice must produce a submit action, got {out:?}");
    };
    dispatch(action, &mut app);
    assert!(
        app.voice_listening(),
        "typed /voice + Enter must start recording in plan mode"
    );
}

#[test]
fn voice_on_welcome_noop_when_startup_gated() {
    // Auth or folder trust unresolved: voice must not create a session (that would bypass the startup gate)
    // It stays a silent no-op on welcome
    let mut app = test_app();
    app.auth_state = AuthState::Pending { error: None };
    app.voice_mode_enabled = true;
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    dispatch(Action::EnableVoiceMode, &mut app);

    assert!(app.agents.is_empty(), "no session created while gated");
    assert!(matches!(app.active_view, ActiveView::Welcome));
    assert!(!app.voice_listening());
}

#[test]
fn voice_final_appends_to_prompt_with_single_space() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Stopping {
        submit_snapshot: None,
        session: 1,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    let p = &mut app.agents.get_mut(&id).unwrap().prompt;
    p.set_text("hello");
    p.set_cursor(5);
    let redraw = crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 1,
            text: "world".into(),
        },
    );
    assert!(redraw);
    let p = &app.agents.get(&id).unwrap().prompt;
    assert_eq!(p.text(), "hello world");
    assert_eq!(p.cursor(), "hello world".len());
}

#[test]
fn voice_final_preserves_mid_text_cursor() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: Some("partial".into()),
    };
    let p = &mut app.agents.get_mut(&id).unwrap().prompt;
    p.set_text("hello world");
    p.set_cursor(5);

    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 1,
            text: "again".into(),
        },
    );

    let p = &app.agents.get(&id).unwrap().prompt;
    assert_eq!(p.text(), "hello world again");
    assert_eq!(p.cursor(), 5);
    assert!(app.voice_listening());
    assert!(app.voice_interim().is_none());
}

#[test]
fn voice_final_into_empty_prompt_has_no_leading_space() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Stopping {
        submit_snapshot: None,
        session: 1,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 1,
            text: "hi there".into(),
        },
    );
    let p = &app.agents.get(&id).unwrap().prompt;
    assert_eq!(p.text(), "hi there");
    assert_eq!(p.cursor(), "hi there".len());
}

#[test]
fn voice_final_replaces_whitespace_only_draft() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Stopping {
        submit_snapshot: None,
        session: 1,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    let p = &mut app.agents.get_mut(&id).unwrap().prompt;
    p.set_text("  \n");
    p.set_cursor(0);
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 1,
            text: "hi".into(),
        },
    );
    let p = &app.agents.get(&id).unwrap().prompt;
    assert_eq!(p.text(), "hi");
    assert_eq!(p.cursor(), 2);
}

#[test]
fn voice_final_preserves_trailing_newline() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Stopping {
        submit_snapshot: None,
        session: 1,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .set_text("line one\n");
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 1,
            text: "line two".into(),
        },
    );
    // Newline preserved: dictation lands on the new line.
    assert_eq!(
        app.agents.get(&id).unwrap().prompt.text(),
        "line one\nline two"
    );
}

/// A Ctrl+Space release ends only a session a Ctrl+Space hold started.
/// A recording from `/voice` or a Ctrl+Space toggle is left running; its release isn't ours.
#[test]
fn voice_ctrl_space_release_leaves_toggle_recording_running() {
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_mode_enabled = true;
    app.voice_cmd_tx = Some(tx);

    // Ctrl+Space starts a toggle recording (no hold-ownership).
    dispatch(Action::VoiceToggle, &mut app);
    assert!(app.voice_listening());
    assert!(!app.voice_state.hold());
    let _ = rx.try_recv(); // drain the PttPress

    // A stray Ctrl+Space release must not stop it.
    dispatch(Action::VoiceStop, &mut app);
    assert!(
        app.voice_listening(),
        "Ctrl+Space release must not stop a toggle session"
    );
    assert!(
        rx.try_recv().is_err(),
        "no PttRelease for a non-hold session"
    );
}

/// A free-tier user hitting the voice keybinding gets the usage-limit notice instead of a doomed voice session.
/// The keybinding bypasses the slash registry, so this dispatcher is the enforcement point.
#[test]
fn voice_keybinding_on_restricted_tier_opens_upsell() {
    if !fuigo_voice::AUDIO_SUPPORTED {
        return; // The tier check runs after the AUDIO_SUPPORTED gate.
    }
    let mut app = test_app_with_agent();
    app.voice_mode_enabled = true;
    // A personal login without a subscription tier is free tier, so voice is restricted
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert!(app.is_voice_tier_restricted());

    dispatch(Action::EnableVoiceMode, &mut app);

    assert!(
        app.agents.get(&AgentId(0)).unwrap().question_view.is_some(),
        "restricted-tier voice keybinding must open the usage-limit notice"
    );
    assert!(
        !app.voice_listening(),
        "voice must not start on a restricted tier"
    );
}

/// A paid-tier user's voice keybinding is not intercepted by the tier gate.
#[test]
fn voice_keybinding_on_paid_tier_not_gated() {
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    app.voice_mode_enabled = true;
    let meta = fuigo_shell::auth::AuthMeta {
        subscription_tier: Some("SuperGrok".into()),
        ..Default::default()
    };
    app.apply_auth_meta(&meta);
    assert!(!app.is_voice_tier_restricted());

    dispatch(Action::EnableVoiceMode, &mut app);

    // No upsell modal; the paid user proceeds down the normal voice path
    assert!(
        app.agents.get(&AgentId(0)).unwrap().question_view.is_none(),
        "paid-tier voice must not be intercepted by the tier gate"
    );
}

/// R-128 (1): a free tier with `local_stt_url` set keeps `/voice` in the slash list (not hidden by the tier gate).
#[test]
fn free_tier_with_local_stt_shows_voice_slash_command() {
    let mut app = test_app_with_agent();
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert!(app.is_voice_tier_restricted());
    app.voice_config.local_stt_url = Some("http://127.0.0.1:8080/inference".into());
    app.apply_tier_restrictions();
    assert!(
        !app.is_voice_tier_restricted(),
        "/voice must show with a local server"
    );
}

/// R-133 (4): a signed-out start (no `auth_meta`, no local server) keeps `/usage`, `/imagine` and `/voice`
/// visible: the startup re-apply must be a no-op without `local_stt_url`.
#[test]
fn signed_out_start_without_local_stt_keeps_restricted_commands_visible() {
    let mut app = test_app_with_agent();
    assert!(app.voice_config.local_stt_url.is_none());
    app.reapply_tier_restrictions_for_local_stt();
    assert!(app.tier_restricted_commands.is_empty());
    assert!(!app.is_voice_tier_restricted());
}

/// D4: with `[voice].local_stt_url` set no dictation reaches the cloud, so the keybinding's tier
/// gate is lifted; the first use shows where the audio goes, once per process.
#[test]
fn voice_keybinding_with_local_stt_skips_tier_gate_and_notices_once() {
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    app.voice_mode_enabled = true;
    app.apply_auth_meta(&fuigo_shell::auth::AuthMeta::default());
    assert!(app.is_voice_tier_restricted());
    app.voice_config.local_stt_url = Some("http://127.0.0.1:8080/v1/audio/transcriptions".into());
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    dispatch(Action::EnableVoiceMode, &mut app);
    let agent = app.agents.get(&AgentId(0)).unwrap();
    assert!(
        agent.question_view.is_none(),
        "no upsell with a local server"
    );
    assert!(
        app.voice_listening(),
        "local dictation starts on a restricted tier"
    );
    let toast = agent
        .toast
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_default();
    assert!(
        last_system_text(&app, AgentId(0)).contains(
            "Dictation is going to http://127.0.0.1:8080/v1/audio/transcriptions on this machine. \
             Any local program listening there receives your audio. Its text waits for Enter"
        ),
        "the full notice lands in scrollback"
    );
    assert!(
        toast.contains("127.0.0.1:8080"),
        "first use names the URL: {toast:?}"
    );

    // Stop, clear the toast, press again: the notice is not repeated.
    dispatch(Action::VoiceToggle, &mut app);
    while rx.try_recv().is_ok() {}
    app.voice_state = VoiceState::Idle;
    app.agents.get_mut(&AgentId(0)).unwrap().toast = None;
    dispatch(Action::EnableVoiceMode, &mut app);
    assert!(app.voice_listening());
    assert!(
        app.agents.get(&AgentId(0)).unwrap().toast.is_none(),
        "the notice shows once"
    );
}

#[test]
fn voice_interim_sets_then_error_clears_state() {
    let mut app = test_app_with_agent();
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(AgentId(0)),
        interim: None,
    };
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::InterimTranscript {
            session: 1,
            text: "partial".into(),
        },
    );
    assert_eq!(app.voice_interim(), Some("partial"));

    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: 1,
            message: "boom".into(),
            hint: None,
        },
    );
    assert!(!app.voice_listening());
    assert!(app.voice_interim().is_none());
}

#[test]
fn voice_error_hint_lands_in_bound_agent_scrollback() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let before = app.agents.get(&id).unwrap().scrollback.len();

    // Hint follows the bound target (like finals), not the active view.
    app.active_view = ActiveView::AgentDashboard;
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: 1,
            message: "no speech detected".into(),
            hint: Some("allow terminal mic access in system settings".into()),
        },
    );
    let agent = app.agents.get(&id).unwrap();
    assert_eq!(agent.scrollback.len(), before + 1);
    let text = match agent
        .scrollback
        .get(agent.scrollback.len() - 1)
        .map(|e| &e.block)
    {
        Some(crate::scrollback::block::RenderBlock::System(b)) => b.text.as_str(),
        other => panic!("expected system hint block, got {other:?}"),
    };
    assert!(
        text.contains("no speech detected")
            && text.contains("allow terminal mic access in system settings"),
        "scrollback should carry short message + long hint, got {text:?}"
    );

    // A message that is already a sentence must not gain a second full stop.
    // The real one is "No speech was detected. Voice stopped.", which rendered
    // as "Voice stopped.." to the user.
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: 1,
            message: "No speech was detected. Voice stopped.".into(),
            hint: Some("check the input device".into()),
        },
    );
    let agent = app.agents.get(&id).unwrap();
    let text = match agent
        .scrollback
        .get(agent.scrollback.len() - 1)
        .map(|e| &e.block)
    {
        Some(crate::scrollback::block::RenderBlock::System(b)) => b.text.as_str(),
        other => panic!("expected system hint block, got {other:?}"),
    };
    assert!(!text.contains(".."), "doubled full stop in {text:?}");
    assert!(
        text.contains("Voice stopped. check the input device"),
        "{text:?}"
    );

    // No hint while still bound: toast only, no scrollback growth
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    let before = app.agents.get(&id).unwrap().scrollback.len();
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: 1,
            message: "boom".into(),
            hint: None,
        },
    );
    assert_eq!(app.agents.get(&id).unwrap().scrollback.len(), before);
}

#[test]
fn voice_error_hint_dropped_for_dashboard_dispatch() {
    // The dispatch box has no scrollback; only the dashboard toast survives.
    let mut app = test_app_with_agent();
    app.active_view = ActiveView::AgentDashboard;
    ensure_dashboard_state(&mut app);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::DashboardDispatch,
        interim: None,
    };
    let before = app.agents.get(&AgentId(0)).unwrap().scrollback.len();
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: 1,
            message: "no speech detected".into(),
            hint: Some("allow terminal mic access in system settings".into()),
        },
    );
    assert_eq!(
        app.agents.get(&AgentId(0)).unwrap().scrollback.len(),
        before
    );
    assert!(
        app.dashboard
            .as_ref()
            .is_some_and(|d| d.error_toast.is_some())
    );
}

#[test]
fn voice_interim_ignored_after_stop() {
    // Late interim events that arrive after recording stopped must not repopulate the overlay
    let mut app = test_app_with_agent();
    app.voice_state = VoiceState::Idle; // Not recording, so interim is None
    let redraw = crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::InterimTranscript {
            session: 1,
            text: "late".into(),
        },
    );
    assert!(!redraw, "stale interim event must not request a redraw");
    assert!(
        app.voice_interim().is_none(),
        "stale interim event must not set voice_interim"
    );
}

#[test]
fn voice_interim_kept_on_stop_then_cleared_by_final() {
    // An explicit stop keeps the last interim on screen (no flicker) until the trailing final commits it; the final then clears the interim
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: Some("partial".into()),
    };

    app.voice_stop_keeping_final();
    assert!(!app.voice_listening());
    assert_eq!(
        app.voice_interim(),
        Some("partial"),
        "stop keeps the interim"
    );

    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 1,
            text: "partial".into(),
        },
    );
    assert_eq!(app.voice_interim(), None, "final clears the interim");
    assert_eq!(app.agents.get(&id).unwrap().prompt.text(), "partial");
}

#[test]
fn voice_toggle_starts_and_stops() {
    // Starting routes through the `/voice` gate, which requires compiled-in audio capture; skip on builds without a `cpal` backend
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_mode_enabled = true;
    app.voice_ui_active = true;
    app.voice_cmd_tx = Some(tx);

    dispatch(Action::VoiceToggle, &mut app);
    assert!(app.voice_listening());
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::PttPress { .. })
    ));

    dispatch(Action::VoiceToggle, &mut app);
    assert!(!app.voice_listening());
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::PttRelease { .. })
    ));
}

#[test]
fn voice_toggle_silent_no_op_when_flag_disabled() {
    // With the voice gate off (kill switch or env force-off), the voice key is a silent no-op: no recording, and no toast
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_mode_enabled = false;
    app.voice_cmd_tx = Some(tx);
    dispatch(Action::VoiceToggle, &mut app);
    assert!(
        !app.voice_listening(),
        "must not start recording when the flag is off"
    );
    assert!(
        !app.voice_ui_active,
        "voice mode must not arm with flag off"
    );
    assert!(rx.try_recv().is_err(), "no PttPress with flag off");
}

#[test]
fn voice_toggle_starts_without_voice_mode_prereq() {
    // Ctrl+Space is a direct start; it no longer requires `/voice` first
    // Skip when audio capture isn't compiled in (see sibling test).
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_mode_enabled = true;
    app.voice_ui_active = false;
    app.voice_cmd_tx = Some(tx);
    dispatch(Action::VoiceToggle, &mut app);
    assert!(app.voice_ui_active, "Ctrl+Space enables voice mode");
    assert!(
        app.voice_listening(),
        "Ctrl+Space starts recording without a /voice prerequisite"
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::PttPress { .. })
    ));
}

#[test]
fn voice_mode_enable_starts_recording_and_stays_on() {
    // `/voice` gates on compiled-in audio capture; skip when the build has no `cpal` backend (e.g. Bazel or headless), where enabling is a no-op.
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_mode_enabled = true;
    app.voice_cmd_tx = Some(tx);

    // `EnableVoiceMode` (the Ctrl+Space hold-press start) begins recording when the pipeline is already up
    dispatch(Action::EnableVoiceMode, &mut app);
    assert!(app.voice_ui_active);
    assert!(app.voice_listening(), "start begins recording");
    assert!(
        !app.voice_state.pending_cold_start(),
        "pipeline already up — no re-request"
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::PttPress { .. })
    ));

    // `EnableVoiceMode` is start-only (not a toggle): running it again while already recording is idempotent, no stop, no second PttPress
    dispatch(Action::EnableVoiceMode, &mut app);
    assert!(app.voice_ui_active, "start never turns voice mode off");
    assert!(app.voice_listening());
    assert!(
        rx.try_recv().is_err(),
        "no second PttPress while already recording"
    );
}

#[test]
fn voice_mode_on_requests_lazy_pipeline_when_missing() {
    // Skip when audio capture isn't compiled in (see sibling test).
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    app.voice_mode_enabled = true;
    // No voice_cmd_tx: the first /voice asks the event loop to spawn
    dispatch(Action::EnableVoiceMode, &mut app);
    assert!(app.voice_ui_active);
    assert!(
        app.voice_state.pending_cold_start(),
        "event loop should spawn the pipeline and auto-start capture"
    );
}

#[test]
fn voice_toggle_while_spawn_pending_keeps_start_armed() {
    // A second Ctrl+Space while the pipeline is still spawning re-affirms the queued start rather than cancelling it
    // There's no visible recording yet to toggle off
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    app.voice_mode_enabled = true;
    app.voice_state = VoiceState::ColdStart {
        hold: false,
        target: VoiceTarget::Agent(AgentId(0)),
        submit_snapshot: None,
    };

    dispatch(Action::VoiceToggle, &mut app);
    assert!(
        app.voice_state.pending_cold_start(),
        "Ctrl+Space re-affirms the queued auto-start (does not cancel it)"
    );
    assert!(!app.voice_listening());
}

#[test]
fn voice_toggle_preserves_pending_ctrl_space_hold_cancel() {
    // A Ctrl+Space quick-tap queues a hold-owned cold-start
    // A Ctrl+Space toggle arriving before the pipeline spawns must re-affirm it without clearing hold-ownership
    // The matching Ctrl+Space release then still cancels the tap
    if !fuigo_voice::AUDIO_SUPPORTED {
        return;
    }
    let mut app = test_app_with_agent();
    app.voice_mode_enabled = true;
    app.voice_state = VoiceState::ColdStart {
        hold: true,
        target: VoiceTarget::Agent(AgentId(0)),
        submit_snapshot: None,
    };

    dispatch(Action::VoiceToggle, &mut app);
    assert!(
        app.voice_state.hold(),
        "toggle must not clear the Ctrl+Space hold-ownership"
    );

    dispatch(Action::VoiceStop, &mut app);
    assert!(
        !app.voice_state.pending_cold_start(),
        "the matching Ctrl+Space release still cancels the queued tap"
    );
}

#[test]
fn voice_toggle_can_always_stop_even_with_flag_disabled() {
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    // Recording was started while the flag was on, then it flipped off.
    app.voice_cmd_tx = Some(tx);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(AgentId(0)),
        interim: None,
    };
    app.voice_mode_enabled = false;
    app.voice_ui_active = false;

    dispatch(Action::VoiceToggle, &mut app);
    assert!(
        !app.voice_listening(),
        "must stop an active recording even with the flag off"
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::PttRelease { .. })
    ));
}

#[test]
fn voice_stop_stops_and_drops_pending_cold_start() {
    // The Ctrl+Space hold release stops capture and cancels a queued cold-start
    // A release that arrives while the pipeline is still spawning can't leave a hot mic running after the key is up
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    // A live recording started by a Ctrl+Space hold-press
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: true,
        target: VoiceTarget::Agent(AgentId(0)),
        interim: None,
    };

    dispatch(Action::VoiceStop, &mut app);
    assert!(!app.voice_listening());
    assert!(!app.voice_state.pending_cold_start());
    assert!(!app.voice_state.hold());
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::PttRelease { .. })
    ));
}

/// A stray Ctrl+Space release must NOT cancel a cold-start queued by `/voice` or a Ctrl+Space toggle (`hold` is false for those).
#[test]
fn voice_stop_leaves_non_hold_cold_start_armed() {
    let mut app = test_app_with_agent();
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    // Queued by /voice, not Ctrl+Space (hold inactive).
    app.voice_state = VoiceState::ColdStart {
        hold: false,
        target: VoiceTarget::Agent(AgentId(0)),
        submit_snapshot: None,
    };

    dispatch(Action::VoiceStop, &mut app);
    assert!(
        app.voice_state.pending_cold_start(),
        "a /voice cold-start must survive an unrelated Ctrl+Space release"
    );
}

/// Changing the STT language shuts down a running pipeline (it holds the VoiceConfig it was spawned with) and persists the preference.
/// The next capture then cold-starts a pipeline with the new language.
/// A mid-recording change also ends the in-flight session so the mic indicator clears at once.
/// Otherwise it would linger until the dead pipeline's channel-close is misreported.
#[test]
fn voice_stt_language_change_recycles_pipeline() {
    let mut app = test_app_with_agent();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(AgentId(0)),
        interim: Some("hola".to_string()),
    };

    let effects = dispatch(Action::SetVoiceSttLanguage("es".to_string()), &mut app);

    assert_eq!(app.voice_config.language, "es");
    assert_eq!(app.current_ui.voice_stt_language.as_deref(), Some("es"));
    assert!(
        app.voice_cmd_tx.is_none(),
        "handle must drop so the event loop respawns with the new config"
    );
    assert!(
        !app.voice_listening(),
        "recycling the pipeline must end the in-flight session (no lingering hot mic)"
    );
    // The release comes first, then the shutdown. This test previously asserted
    // that `Shutdown` was the *only* command, which held only because the sender
    // was taken out of the `AppView` before `voice_reset` ran -- so the reset had
    // nothing to send to and the microphone was never actually released.
    assert!(
        matches!(
            rx.try_recv(),
            Ok(fuigo_voice::VoiceCommand::PttRelease { .. })
        ),
        "the in-flight session must be released before the pipeline is torn down"
    );
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::Shutdown)
    ));
    assert!(matches!(
        effects.as_slice(),
        [Effect::PersistSetting {
            key: "voice_stt_language",
            ..
        }]
    ));
}

/// With the UI key unset and a `[voice].language` in effect, selecting the UI default (English) must still commit.
/// The rollback value is the language actually in effect, not the unset-UI default.
#[test]
fn voice_stt_language_english_commits_over_voice_config_language() {
    let mut app = test_app_with_agent();
    app.voice_config.language = "es".into(); // [voice].language; UI key unset

    let effects = dispatch(Action::SetVoiceSttLanguage("en".to_string()), &mut app);

    assert_eq!(app.voice_config.language, "en");
    assert_eq!(app.current_ui.voice_stt_language.as_deref(), Some("en"));
    assert!(matches!(
        effects.as_slice(),
        [Effect::PersistSetting {
            key: "voice_stt_language",
            value: crate::settings::SettingValue::Enum("en"),
            rollback_value: crate::settings::SettingValue::Enum("es"),
        }]
    ));
}

/// Re-selecting the persisted language is a no-op: no persist, and the running pipeline is left alone.
/// An unset UI key never no-ops; the first explicit selection always commits (pins the choice to `[ui]`).
#[test]
fn voice_stt_language_noop_keeps_pipeline() {
    let mut app = test_app_with_agent();
    app.current_ui.voice_stt_language = Some("es".to_string());
    app.voice_config.language = "es".into();
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    let effects = dispatch(Action::SetVoiceSttLanguage("es".to_string()), &mut app);

    assert!(effects.is_empty());
    assert!(app.voice_cmd_tx.is_some(), "pipeline must survive a no-op");
    assert!(rx.try_recv().is_err());

    // An unset UI key with a matching live value still commits (pins the choice)
    // The language is unchanged, so the pipeline must NOT be recycled
    app.current_ui.voice_stt_language = None;
    let effects = dispatch(Action::SetVoiceSttLanguage("es".to_string()), &mut app);
    assert!(!effects.is_empty(), "explicit pick must persist when unset");
    assert_eq!(app.current_ui.voice_stt_language.as_deref(), Some("es"));
    assert!(
        app.voice_cmd_tx.is_some(),
        "re-pinning the same language must not cut off dictation"
    );
    assert!(
        rx.try_recv().is_err(),
        "no Shutdown when language is unchanged"
    );

    // A non-canonical stored value (hand-edited or invalid on disk) re-commits so the clean canonical is rewritten
    // Still no language change, so the pipeline survives
    app.current_ui.voice_stt_language = Some("ES!".to_string());
    let effects = dispatch(Action::SetVoiceSttLanguage("es".to_string()), &mut app);
    assert!(
        !effects.is_empty(),
        "invalid stored value must be rewritten"
    );
    assert_eq!(app.current_ui.voice_stt_language.as_deref(), Some("es"));
    assert!(
        app.voice_cmd_tx.is_some(),
        "rewriting a non-canonical mirror must not recycle the pipeline"
    );
    assert!(
        rx.try_recv().is_err(),
        "no Shutdown when language is unchanged"
    );
}

/// `auto` is stored as the preference (not a resolved locale code) so the voice crate re-resolves it from the locale on each STT connect.
#[test]
fn voice_stt_language_auto_stored_unresolved() {
    let mut app = test_app_with_agent();

    let _ = dispatch(Action::SetVoiceSttLanguage("auto".to_string()), &mut app);

    assert_eq!(app.voice_config.language, "auto");
    assert_eq!(app.current_ui.voice_stt_language.as_deref(), Some("auto"));
}

#[test]
fn voice_submit_includes_interim() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.agents.get_mut(&id).unwrap().prompt.set_text("hello");
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: Some("world".into()),
    };

    let effects = dispatch(Action::SendPrompt("hello".into()), &mut app);
    let Effect::SendPrompt { text, .. } = &effects[0] else {
        panic!("expected SendPrompt, got {effects:?}");
    };
    assert_eq!(text.text, "hello world");
    assert!(!app.voice_listening());
    assert!(matches!(
        rx.try_recv(),
        Ok(fuigo_voice::VoiceCommand::PttRelease { .. })
    ));
}

#[test]
fn voice_submit_interim_only() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: Some("ghost only".into()),
    };

    let effects = dispatch(Action::SendPrompt(String::new()), &mut app);
    let Effect::SendPrompt { text, .. } = &effects[0] else {
        panic!("expected SendPrompt, got {effects:?}");
    };
    assert_eq!(text.text, "ghost only");
    assert!(!app.voice_listening());
}

#[test]
fn voice_submit_follow_up_keeps_chip_literal() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().prompt.set_text("draft");
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 1,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: Some("dictated".into()),
    };

    let effects = dispatch(Action::SubmitFollowUp("chip text".into()), &mut app);
    let Effect::SendPrompt { text, .. } = &effects[0] else {
        panic!("expected SendPrompt, got {effects:?}");
    };
    assert_eq!(text.text, "chip text");
    assert_eq!(app.agents.get(&id).unwrap().prompt.text(), "draft dictated");
    assert!(!app.voice_listening());
}

// --- Session identity: where a transcript goes when the user has moved on ----

/// The bug session ids exist for: dictate into agent A, re-press while looking
/// at agent B, and A's transcript arrives after the switch. Routing by "whatever
/// is bound now" spliced A's words into B's prompt.
#[test]
fn a_detached_transcript_lands_in_the_box_it_was_dictated_into() {
    let mut app = test_app_with_two_agents();
    let (a, b) = (AgentId(0), AgentId(1));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    app.voice_begin_recording(VoiceTarget::Agent(a), false);
    let first = app.voice_state.session().expect("recording has a session");
    // The user re-presses, now bound to B. A's recording is still uploading.
    app.voice_begin_recording(VoiceTarget::Agent(b), false);
    let second = app.voice_state.session().expect("recording has a session");
    assert_ne!(first, second, "each press mints a new session");

    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: first,
            text: "words for A".into(),
        },
    );

    assert_eq!(app.agents.get(&a).unwrap().prompt.text(), "words for A");
    assert_eq!(
        app.agents.get(&b).unwrap().prompt.text(),
        "",
        "the newer target must not receive the older session's dictation"
    );
}

/// A hard teardown is a cancel. Dictation the user cancelled must not reappear
/// in a prompt box once its upload finishes.
#[test]
fn a_transcript_from_a_hard_reset_session_is_dropped() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().unwrap();
    app.voice_reset();

    let redraw = crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session,
            text: "cancelled".into(),
        },
    );
    assert!(!redraw);
    assert_eq!(app.agents.get(&id).unwrap().prompt.text(), "");
}

/// The hot-mic hazard: an older session's failure must not tear down the
/// recording the user has since started.
#[test]
fn a_stale_error_does_not_reset_a_live_recording() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let stale = app.voice_state.session().unwrap();
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let live = app.voice_state.session().unwrap();

    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: stale,
            message: "upload failed".into(),
            hint: None,
        },
    );

    assert!(
        app.voice_listening(),
        "the live recording must survive an older session's failure"
    );
    assert_eq!(app.voice_state.session(), Some(live));
}

/// The current session's own failure still tears the dictation down: a dead mic
/// or a refused endpoint should not leave a listening UI behind.
#[test]
fn the_current_sessions_error_still_resets() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().unwrap();
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session,
            message: "No speech was detected. Voice stopped.".into(),
            hint: None,
        },
    );
    assert!(!app.voice_listening());
    assert!(matches!(app.voice_state, VoiceState::Idle));
}

/// A superseded session that then fails is news the user is owed -- those words
/// are gone -- but it is not a teardown.
#[test]
fn a_detached_session_failure_is_reported_without_a_reset() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let stale = app.voice_state.session().unwrap();
    app.voice_begin_recording(VoiceTarget::Agent(id), false);

    let redraw = crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: stale,
            message: "An earlier dictation was dropped".into(),
            hint: None,
        },
    );
    assert!(redraw, "the user must be told");
    assert!(app.voice_listening(), "but nothing is torn down");
    assert!(
        !app.voice_detached.iter().any(|(s, _)| *s == stale),
        "a resolved session is forgotten"
    );
}

/// An interim for a session that is no longer on screen would overwrite the
/// overlay of the recording being made now.
#[test]
fn a_stale_interim_is_dropped() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 9,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: Some("live".into()),
    };
    let redraw = crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::InterimTranscript {
            session: 8,
            text: "stale".into(),
        },
    );
    assert!(!redraw);
    assert_eq!(app.voice_interim(), Some("live"));
}

/// Delivering text does not end the turn; `SessionEnded` does. A final that is
/// suppressed as a duplicate would otherwise leave the session hanging, and a
/// correction arriving after the first final would have no owner.
#[test]
fn the_session_ends_on_session_ended_not_on_a_final() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Stopping {
        submit_snapshot: None,
        session: 3,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 3,
            text: "once".into(),
        },
    );
    assert!(
        matches!(app.voice_state, VoiceState::Stopping { .. }),
        "the text landed, but the pipeline has not said the turn is over"
    );

    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::SessionEnded { session: 3 },
    );
    assert!(matches!(app.voice_state, VoiceState::Idle));

    // Past the end, a stray event for that session has no claim on anything.
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 3,
            text: "twice".into(),
        },
    );
    assert_eq!(app.agents.get(&id).unwrap().prompt.text(), "once");
}

/// Streaming emits a final per `speech_final` pause and keeps the mic open, so
/// a final while `Recording` must not end the session.
#[test]
fn a_final_while_recording_keeps_the_session_live() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_state = VoiceState::Recording {
        submit_snapshot: None,
        session: 4,
        hold: false,
        target: VoiceTarget::Agent(id),
        interim: None,
    };
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 4,
            text: "first".into(),
        },
    );
    assert!(app.voice_listening());
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: 4,
            text: "second".into(),
        },
    );
    assert_eq!(app.agents.get(&id).unwrap().prompt.text(), "first second");
}

// --- Enter during a batch dictation: who owns the key ------------------------

/// The interception's reason for existing: with an empty composer no view turns
/// Enter into a send, so without this the key would do nothing at all while the
/// microphone stayed open.
#[test]
fn enter_during_a_batch_recording_stops_it_and_is_consumed() {
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.agents
        .get_mut(&id)
        .unwrap()
        .set_active_pane(crate::views::agent::ActivePane::Prompt, false);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);

    let out = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));

    assert!(matches!(out, InputOutcome::Changed));
    assert!(!app.voice_listening(), "the recording is ended");
    assert!(
        matches!(app.voice_state, VoiceState::Stopping { .. }),
        "and kept, so the transcript still has somewhere to land: {:?}",
        app.voice_state
    );
}

/// A blocking card sits *over* a visible prompt without being a modal, so the
/// weaker "is the box on screen" check let the interception steal its Enter and
/// leave it unanswerable. The dictation is worth less than the ability to answer.
#[test]
fn enter_belongs_to_an_open_blocking_card_not_to_the_dictation() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.agents
        .get_mut(&id)
        .unwrap()
        .set_active_pane(crate::views::agent::ActivePane::Prompt, false);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    app.agents.get_mut(&id).unwrap().plan_approval_view =
        Some(crate::app::agent_view::test_fixtures::make_plan_approval_view_state());

    let _ = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));

    assert!(
        app.voice_listening(),
        "the interception must not fire while something inline owns Enter"
    );
}

/// Same rule for a pane that is not the prompt: Enter there is the pane's.
#[test]
fn enter_outside_the_prompt_pane_does_not_stop_the_dictation() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    app.agents
        .get_mut(&id)
        .unwrap()
        .set_active_pane(crate::views::agent::ActivePane::Scrollback, false);

    let _ = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));

    assert!(app.voice_listening());
}

/// The interception tells the user "press Enter again to send". Doing exactly
/// that, before the upload finishes, used to destroy the dictation: the second
/// Enter reached the submit funnel, which keyed its soft-stop on
/// `voice_listening()` -- false in `Stopping` -- and hard-reset instead, so the
/// arriving final belonged to no one and was dropped without a toast.
#[test]
fn following_the_press_enter_again_advice_does_not_lose_the_dictation() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.agents
        .get_mut(&id)
        .unwrap()
        .set_active_pane(crate::views::agent::ActivePane::Prompt, false);
    app.agents.get_mut(&id).unwrap().prompt.set_text("fix the");
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().expect("recording");

    // First Enter: the interception stops the capture and says to press again.
    let _ = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(matches!(app.voice_state, VoiceState::Stopping { .. }));

    // Second Enter, while the upload is still in flight: this submits.
    let _ = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));

    // The transcript arrives afterwards and must still have somewhere to go.
    let redraw = crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session,
            text: "the build".into(),
        },
    );
    assert!(redraw, "the dictation must be delivered, not dropped");
    assert!(
        app.agents
            .get(&id)
            .unwrap()
            .prompt
            .text()
            .contains("the build"),
        "the words the user spoke must land in the box they dictated into, got {:?}",
        app.agents.get(&id).unwrap().prompt.text()
    );
}

/// A routine failure on the *current* session must not destroy transcripts that
/// other sessions are still uploading.
///
/// The sequence is ordinary: dictate into A, re-press, then say nothing — the
/// no-speech watchdog fires for the new session. An earlier revision cleared the
/// whole detached ledger on any error teardown, so A's words vanished silently.
#[test]
fn a_current_session_failure_does_not_cancel_other_sessions_transcripts() {
    let mut app = test_app_with_two_agents();
    let (a, b) = (AgentId(0), AgentId(1));
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    app.voice_begin_recording(VoiceTarget::Agent(a), false);
    let first = app.voice_state.session().unwrap();
    app.voice_begin_recording(VoiceTarget::Agent(b), false);
    let second = app.voice_state.session().unwrap();

    // The new session hits the no-speech watchdog.
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::Error {
            session: second,
            message: "No speech was detected. Voice stopped.".into(),
            hint: None,
        },
    );
    assert!(matches!(app.voice_state, VoiceState::Idle));

    // The first session's upload finishes afterwards. Those words were spoken.
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: first,
            text: "words for A".into(),
        },
    );
    assert_eq!(
        app.agents.get(&a).unwrap().prompt.text(),
        "words for A",
        "an unrelated session's failure must not discard this transcript"
    );
}

/// Turning voice off entirely is different: nothing is left to deliver with, so
/// every pending transcript is abandoned rather than surfacing later.
#[test]
fn cancelling_dictation_wholesale_drops_detached_sessions() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);

    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let first = app.voice_state.session().unwrap();
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    app.voice_cancel_all_dictation();

    let redraw = crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session: first,
            text: "abandoned".into(),
        },
    );
    assert!(!redraw);
    assert_eq!(app.agents.get(&id).unwrap().prompt.text(), "");
}

/// Esc is the way out of a transcription that never lands: Enter is swallowed
/// while one is pending, so without this the composer would be unsendable and
/// uncancellable for as long as the upload hangs.
#[test]
fn esc_abandons_a_pending_transcription() {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.agents
        .get_mut(&id)
        .unwrap()
        .set_active_pane(crate::views::agent::ActivePane::Prompt, false);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let _ = app.handle_input(&Event::Key(KeyEvent::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert!(matches!(app.voice_state, VoiceState::Stopping { .. }));

    let _ = app.handle_input(&Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)));

    assert!(
        matches!(app.voice_state, VoiceState::Idle),
        "Esc must release the composer, got {:?}",
        app.voice_state
    );
}

fn talk_enabled(app: &mut AppView) {
    app.apply_voice_mode_enabled(true);
    app.speaker
        .enable_for_test(std::sync::Arc::new(crate::voice::speak::SilentPlayer));
}

fn start_talk_recording(
    app: &mut AppView,
) -> (u64, tokio::sync::mpsc::Receiver<fuigo_voice::VoiceCommand>) {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    dispatch(Action::EnableVoiceMode, app);
    let session = app.voice_state.session().unwrap();
    assert!(
        matches!(rx.try_recv(), Ok(fuigo_voice::VoiceCommand::PttPress { session: id }) if id == session)
    );
    dispatch(Action::VoiceStop, app);
    assert!(
        matches!(rx.try_recv(), Ok(fuigo_voice::VoiceCommand::PttRelease { session: id }) if id == session)
    );
    (session, rx)
}

fn talk_final(app: &mut AppView, session: u64, text: &str) {
    crate::voice::handle_voice_event(
        app,
        fuigo_voice::VoiceEvent::UtteranceFinal {
            session,
            text: text.into(),
        },
    );
}

#[tokio::test]
async fn voice_talk_with_no_flux_key_explains_without_starting_capture() {
    #[derive(Debug)]
    struct NoFluxKey;
    impl fuigo_voice::VoiceAuthProvider for NoFluxKey {
        fn bearer_for(
            &self,
            _: &str,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + '_>>
        {
            Box::pin(std::future::ready(None))
        }
    }

    let mut app = test_app_with_agent();
    app.apply_voice_mode_enabled(true);
    app.voice_config.api_base = "https://api.fluxrouter.ai".into();
    app.voice_auth = Some(std::sync::Arc::new(NoFluxKey));
    super::super::voice::dispatch_voice_talk(&mut app, false);
    assert!(app.speaker.checking());
    let event = app.speaker.next_event().await;
    crate::voice::speak::handle_event(&mut app, event);

    assert!(!app.speaker.enabled());
    assert!(!app.voice_state.pending_cold_start());
    assert_eq!(
        app.agents[&AgentId(0)].toast.as_ref().unwrap().0,
        crate::voice::speak::NEEDS_KEY,
    );
}

#[test]
fn voice_talk_on_a_restricted_dictation_tier_reaches_the_conversation_gate() {
    let mut app = test_app_with_agent();
    app.apply_voice_mode_enabled(true);
    app.voice_config.api_base = "https://api.fluxrouter.ai".into();
    app.voice_auth = fuigo_voice::StaticVoiceAuth::shared("fixture");
    app.subscription_tier = Some("free".into());
    app.apply_tier_restrictions();

    let effects = dispatch_send_prompt(&mut app, "/voice talk".into());
    let agent = &app.agents[&AgentId(0)];
    assert!(effects.is_empty());
    assert!(agent.question_view.is_none());
    assert!(!app.voice_state.pending_cold_start());
    assert!(
        app.speaker.checking()
            || agent
                .toast
                .as_ref()
                .is_some_and(|(message, _)| message == "Voice mode needs local audio.")
    );
}

#[test]
fn voice_talk_refuses_remote_sessions() {
    let mut app = test_app_with_agent();
    app.apply_voice_mode_enabled(true);
    app.voice_auth = fuigo_voice::StaticVoiceAuth::shared("fixture");
    super::super::voice::dispatch_voice_talk(&mut app, true);
    assert!(!app.speaker.checking());
    assert!(!app.voice_state.pending_cold_start());
    assert_eq!(
        app.agents[&AgentId(0)].toast.as_ref().unwrap().0,
        "Voice mode needs local audio."
    );
}

#[tokio::test]
async fn voice_talk_checks_the_flux_destination_before_enabling() {
    let mut app = test_app_with_agent();
    app.apply_voice_mode_enabled(true);
    app.voice_config.api_base = "https://api.fluxrouter.ai".into();
    app.voice_auth = fuigo_voice::StaticVoiceAuth::shared("fixture");
    super::super::voice::dispatch_voice_talk(&mut app, false);
    assert!(app.speaker.checking());
    assert!(!app.speaker.enabled());
    assert!(!app.voice_state.pending_cold_start());
    let event = app.speaker.next_event().await;
    crate::voice::speak::handle_event(&mut app, event);
    assert!(app.speaker.enabled());
    assert!(!app.voice_state.pending_cold_start());
}

#[test]
fn voice_talk_submits_an_unedited_current_draft() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    app.agents[&AgentId(0)].prompt.set_text("Draft");
    let (session, _rx) = start_talk_recording(&mut app);

    talk_final(&mut app, session, "keeps its words");

    assert!(
        app.pending_effects
            .iter()
            .any(|effect| matches!(effect, Effect::SendPrompt { text, .. }
                if text.as_str() == "Draft keeps its words" && text.is_literal()))
    );
    assert!(app.agents[&AgentId(0)].prompt.text().is_empty());
    assert_eq!(app.voice_state.session(), Some(session));
}

#[test]
fn bare_voice_leaves_talk_and_keeps_dictation_manual() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    dispatch_send_prompt(&mut app, "/voice".into());
    assert!(!app.speaker.enabled());
    assert!(app.voice_listening());
    let session = app.voice_state.session().unwrap();
    app.voice_stop_keeping_final();

    talk_final(&mut app, session, "review these words");

    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "review these words");
}

#[test]
fn voice_talk_sends_spoken_slash_commands_literally() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let before = app.agents[&AgentId(0)].session.is_yolo();
    let (session, _rx) = start_talk_recording(&mut app);

    talk_final(&mut app, session, "/always-approve");

    assert_eq!(app.agents[&AgentId(0)].session.is_yolo(), before);
    assert!(app.pending_effects.iter().any(|effect| {
        matches!(effect, Effect::SendPrompt { text, .. } if text.as_str() == "always-approve" && text.is_literal())
    }));
}

#[test]
fn voice_talk_checks_revision_even_if_the_draft_text_was_restored() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    app.agents[&AgentId(0)].prompt.set_text("original");
    let (session, _rx) = start_talk_recording(&mut app);
    let prompt = &mut app.agents[&AgentId(0)].prompt;
    prompt.set_text("edited");
    prompt.set_text("original");

    talk_final(&mut app, session, "late transcript");

    assert!(app.pending_effects.is_empty());
    assert_eq!(
        app.agents[&AgentId(0)].prompt.text(),
        "original late transcript"
    );
}

#[test]
fn voice_talk_keeps_the_older_draft_after_a_tab_move() {
    let mut app = test_app_with_two_agents();
    talk_enabled(&mut app);
    let (session, _rx) = start_talk_recording(&mut app);
    app.agents[&AgentId(1)].prompt.set_text("another draft");
    app.active_view = ActiveView::Agent(AgentId(1));
    app.enforce_voice_session_bound();

    talk_final(&mut app, session, "older recording");

    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "older recording");
    assert_eq!(app.agents[&AgentId(1)].prompt.text(), "another draft");
}

#[test]
fn voice_talk_drops_a_cancelled_recording() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let (session, _rx) = start_talk_recording(&mut app);
    app.handle_input(&crossterm::event::Event::Key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        ),
    ));

    talk_final(&mut app, session, "abandoned recording");

    assert!(app.pending_effects.is_empty());
    assert!(app.agents[&AgentId(0)].prompt.text().is_empty());
}

#[test]
fn voice_talk_leaves_local_transcripts_for_enter() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    app.voice_config.local_stt_url = Some("http://127.0.0.1:8080/inference".into());
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_begin_recording(VoiceTarget::Agent(AgentId(0)), true);
    let session = app.voice_state.session().unwrap();
    app.voice_stop_keeping_final();

    talk_final(&mut app, session, "/always-approve");

    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "always-approve");
}

#[test]
fn voice_talk_leaves_truncated_transcripts_for_enter() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let (session, _rx) = start_talk_recording(&mut app);
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceTruncated {
            session,
            text: "partial transcript".into(),
            limit_secs: 300,
        },
    );

    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "partial transcript");
}

#[test]
fn voice_talk_chord_stops_reply_and_records_without_cancelling_the_turn() {
    use std::{
        future::Future,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    struct Player(Arc<AtomicBool>);
    impl Drop for Player {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    struct Backend(Arc<AtomicBool>);
    impl crate::voice::speak::Speak for Backend {
        fn speak(
            self: Arc<Self>,
            _: fuigo_voice::VoiceConfig,
            _: fuigo_voice::SharedVoiceAuth,
            _: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), fuigo_voice::tts::TtsError>> + Send>> {
            let player = Player(self.0.clone());
            Box::pin(async move {
                let _player = player;
                std::future::pending().await
            })
        }
    }

    let mut app = test_app_with_agent();
    app.apply_voice_mode_enabled(true);
    let stopped = Arc::new(AtomicBool::new(false));
    app.speaker
        .enable_for_test(Arc::new(Backend(stopped.clone())));
    app.voice_auth = fuigo_voice::StaticVoiceAuth::shared("fixture");
    let id = AgentId(0);
    app.agents[&id].session.state = AgentState::TurnRunning;
    app.agents[&id].session.current_prompt_id = Some("turn".into());
    let update =
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(acp::ContentBlock::Text(
            acp::TextContent::new("First sentence. Queued second sentence. "),
        )));
    app.speaker
        .receive(id, "turn", true, &update, &app.voice_config);
    crate::voice::speak::advance(&mut app);
    assert!(app.speaker.playing());

    let (session, _rx) = start_talk_recording(&mut app);
    assert!(stopped.load(Ordering::Relaxed));
    assert!(app.agents[&id].session.state.is_turn_running());
    crate::voice::handle_voice_event(&mut app, fuigo_voice::VoiceEvent::SessionEnded { session });
    app.speaker
        .receive(id, "turn", true, &update, &app.voice_config);
    crate::voice::speak::advance(&mut app);
    assert!(
        !app.speaker.playing(),
        "queued and later sentences were muted"
    );
}

#[test]
fn voice_talk_paid_plan_response_turns_conversation_off() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    crate::voice::speak::handle_event(
        &mut app,
        crate::voice::speak::SpeakerEvent::Played(Err(fuigo_voice::tts::TtsError::PaidPlan)),
    );
    assert!(!app.speaker.enabled());
    assert_eq!(
        app.agents[&AgentId(0)].toast.as_ref().unwrap().0,
        "Voice replies need a paid Flux plan"
    );
}

#[test]
fn voice_talk_detached_upload_stays_in_the_original_draft() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let (older, _older_rx) = start_talk_recording(&mut app);
    let (current, _current_rx) = start_talk_recording(&mut app);

    talk_final(&mut app, older, "older recording");

    assert_eq!(app.voice_state.session(), Some(current));
    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "older recording");
}

#[test]
fn voice_talk_esc_stops_speech_without_cancelling_the_turn() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    app.voice_auth = fuigo_voice::StaticVoiceAuth::shared("fixture");
    let id = AgentId(0);
    app.agents[&id].session.state = AgentState::TurnRunning;
    app.agents[&id].session.current_prompt_id = Some("turn".into());
    let update = acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
        acp::ContentBlock::Text(acp::TextContent::new("A spoken reply. ")),
    ));
    app.speaker
        .receive(id, "turn", true, &update, &app.voice_config);
    crate::voice::speak::advance(&mut app);
    assert!(app.speaker.playing());

    let esc = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    ));
    assert!(matches!(
        app.handle_input(&esc),
        crate::app::app_view::InputOutcome::Changed
    ));
    assert!(!app.speaker.playing());
    assert!(app.agents[&id].session.state.is_turn_running());
    assert!(app.pending_effects.is_empty());
}

#[test]
fn voice_talk_queues_a_new_transcript_while_the_agent_is_running() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    app.leader_mode = false;
    let id = AgentId(0);
    app.agents[&id].session.state = AgentState::TurnRunning;
    app.agents[&id].session.current_prompt_id = Some("turn".into());
    let (session, _rx) = start_talk_recording(&mut app);

    talk_final(&mut app, session, "queued voice prompt");

    assert!(app.agents[&id].session.state.is_turn_running());
    assert_eq!(
        app.agents[&id]
            .session
            .pending_prompts
            .front()
            .unwrap()
            .text
            .as_str(),
        "queued voice prompt"
    );
}

#[test]
fn r383_cold_start_uses_revision_at_chord_press() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let id = AgentId(0);
    app.agents[&id].prompt.set_text("draft");
    dispatch(Action::EnableVoiceMode, &mut app);
    assert!(app.voice_state.pending_cold_start());
    app.agents[&id].prompt.set_text("edited in the input batch");

    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    let VoiceState::ColdStart { hold, target, .. } = app.voice_state else {
        unreachable!();
    };
    app.voice_begin_recording(target, hold);
    let session = app.voice_state.session().unwrap();
    dispatch(Action::VoiceStop, &mut app);
    talk_final(&mut app, session, "dictated");
    assert!(
        app.pending_effects.is_empty(),
        "cold start sent an edited draft"
    );
    assert_eq!(
        app.agents[&id].prompt.text(),
        "edited in the input batch dictated"
    );
}

#[test]
fn r383_fullscreen_subagent_never_sends_the_hidden_parent_draft() {
    for at_press in [true, false] {
        let mut app = test_app_with_agent();
        talk_enabled(&mut app);
        let id = AgentId(0);
        let child_session = make_test_agent_session(&app, AgentId(1), "child");
        let mut child = AgentView::new(child_session, ScrollbackState::new());
        child.is_subagent_view = true;
        app.agents[&id]
            .subagent_views
            .insert("child".into(), Box::new(child));
        if at_press {
            app.agents[&id].active_subagent = Some("child".into());
        }
        let (session, _rx) = start_talk_recording(&mut app);
        app.agents[&id].active_subagent = (!at_press).then(|| "child".into());
        talk_final(&mut app, session, "dictated");
        assert!(
            app.pending_effects.is_empty(),
            "fullscreen child at press={at_press} sent the parent draft"
        );
        assert_eq!(app.agents[&id].prompt.text(), "dictated");
    }
}

#[test]
fn r383_queued_edit_never_enqueues_a_duplicate() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    app.leader_mode = false;
    let id = AgentId(0);
    app.agents[&id].session.state = AgentState::TurnRunning;
    dispatch_send_prompt(&mut app, "original row".into());
    let row_id = app.agents[&id].session.pending_prompts.front().unwrap().id;
    app.agents[&id].enter_queue_edit(row_id, false, None);
    assert_eq!(app.agents[&id].prompt.text(), "original row");

    let (session, _rx) = start_talk_recording(&mut app);
    talk_final(&mut app, session, "dictated");
    let agent = &app.agents[&id];
    assert!(app.pending_effects.is_empty());
    assert_eq!(
        agent.session.pending_prompts.len(),
        1,
        "voice created a second row"
    );
    assert_eq!(
        agent.session.pending_prompts[0].text.as_str(),
        "original row"
    );
    assert_eq!(agent.prompt.text(), "original row dictated");
}

#[test]
fn r383_recorder_exit_while_recording_only_dictates() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    dispatch(Action::EnableVoiceMode, &mut app);
    let session = app.voice_state.session().unwrap();
    assert!(app.voice_listening());
    talk_final(&mut app, session, "unfinished instruction");
    assert!(
        app.pending_effects.is_empty(),
        "recorder exit sent an unfinished turn"
    );
    assert_eq!(
        app.agents[&AgentId(0)].prompt.text(),
        "unfinished instruction"
    );
}

#[test]
fn r383_esc_between_sentences_mutes_before_cancelling() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    app.voice_auth = fuigo_voice::StaticVoiceAuth::shared("fixture");
    let id = AgentId(0);
    app.agents[&id].session.state = AgentState::TurnRunning;
    app.agents[&id].session.current_prompt_id = Some("turn".into());
    let update = acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
        acp::ContentBlock::Text(acp::TextContent::new("A sentence. ")),
    ));
    app.speaker
        .receive(id, "turn", true, &update, &app.voice_config);
    crate::voice::speak::advance(&mut app);
    assert!(app.speaker.playing());
    crate::voice::speak::handle_event(&mut app, crate::voice::speak::SpeakerEvent::Played(Ok(())));
    assert!(!app.speaker.playing());
    let esc = crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    ));
    assert!(matches!(
        app.handle_input(&esc),
        crate::app::app_view::InputOutcome::Changed
    ));
    assert!(app.agents[&id].session.state.is_turn_running());
    app.speaker
        .receive(id, "turn", true, &update, &app.voice_config);
    crate::voice::speak::advance(&mut app);
    assert!(!app.speaker.playing());
    app.handle_input(&esc);
    assert!(
        app.agents[&id]
            .toast
            .as_ref()
            .is_some_and(|(message, _)| message.contains("to cancel the turn"))
    );
}

#[test]
fn r383_manual_dictation_keeps_command_prefixes_literal_on_enter() {
    use crate::app::agent_view::PromptInputMode;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    // R-426: a blank draft takes the words without the slash, and a bare exit word with a full stop
    for (mode, spoken, sent) in [
        (
            PromptInputMode::Normal,
            "/always-approve on",
            "always-approve on",
        ),
        (PromptInputMode::Normal, "exit", "exit."),
        (
            PromptInputMode::Normal,
            "A phrase /btw still text",
            "A phrase /btw still text",
        ),
    ] {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        app.agents[&id].active_pane = crate::views::agent::ActivePane::Prompt;
        app.agents[&id].prompt_input_mode = mode;
        let (tx, _rx) = tokio::sync::mpsc::channel(8);
        app.voice_cmd_tx = Some(tx);
        app.voice_begin_recording(VoiceTarget::Agent(id), false);
        let session = app.voice_state.session().unwrap();
        app.voice_stop_keeping_final();
        talk_final(&mut app, session, spoken);
        crate::voice::handle_voice_event(
            &mut app,
            fuigo_voice::VoiceEvent::SessionEnded { session },
        );
        let outcome = app.handle_input(&Event::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )));
        let InputOutcome::Action(action) = outcome else {
            panic!("expected a prompt action for {mode:?}");
        };
        let effects = dispatch(action, &mut app);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::SendPrompt { text, .. }
            if text.as_str() == sent && text.is_dictated())),
            "{mode:?}"
        );
    }
}

#[test]
fn r383_draft_sent_during_upload_leaves_transcript_for_enter() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let id = AgentId(0);
    app.agents[&id].prompt.set_text("draft already sent");
    let (session, _rx) = start_talk_recording(&mut app);
    let sent = dispatch_send_prompt(&mut app, "draft already sent".into());
    assert!(
        sent.iter()
            .any(|effect| matches!(effect, Effect::SendPrompt { .. }))
    );
    assert!(app.agents[&id].prompt.text().is_empty());
    talk_final(&mut app, session, "late transcript");
    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&id].prompt.text(), "late transcript");
}

#[test]
fn r383_session_rebound_during_upload_leaves_transcript_for_enter() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let (session, _rx) = start_talk_recording(&mut app);
    app.agents[&AgentId(0)].session.session_id = Some(acp::SessionId::new("replacement"));
    talk_final(&mut app, session, "late transcript");
    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "late transcript");
}

#[test]
fn r383_interrupted_upload_stays_manual_even_if_the_user_has_stopped() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let (session, _rx) = start_talk_recording(&mut app);
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::UtteranceInterrupted {
            session,
            text: "partial recording".into(),
        },
    );
    assert!(app.pending_effects.is_empty());
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "partial recording");
}

#[test]
fn r383_non_normal_input_mode_at_either_boundary_stays_manual() {
    use crate::app::agent_view::PromptInputMode;
    for mode in [PromptInputMode::Bash, PromptInputMode::Remember] {
        for at_press in [true, false] {
            let mut app = test_app_with_agent();
            talk_enabled(&mut app);
            let id = AgentId(0);
            if at_press {
                app.agents[&id].prompt_input_mode = mode;
            }
            let (session, _rx) = start_talk_recording(&mut app);
            app.agents[&id].prompt_input_mode = if at_press {
                PromptInputMode::Normal
            } else {
                mode
            };
            talk_final(&mut app, session, "dictated");
            assert!(
                app.pending_effects.is_empty(),
                "{mode:?} at press={at_press}"
            );
            assert_eq!(app.agents[&id].prompt.text(), "dictated");
        }
    }
}

fn r412_dictate(
    app: &mut AppView,
    spoken: &str,
) -> tokio::sync::mpsc::Receiver<fuigo_voice::VoiceCommand> {
    let id = AgentId(0);
    app.agents[&id].active_pane = crate::views::agent::ActivePane::Prompt;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().unwrap();
    app.voice_stop_keeping_final();
    talk_final(app, session, spoken);
    crate::voice::handle_voice_event(app, fuigo_voice::VoiceEvent::SessionEnded { session });
    assert!(app.agents[&id].prompt.dictated());
    rx
}

fn r412_key(
    app: &mut AppView,
    code: crossterm::event::KeyCode,
) -> crate::app::app_view::InputOutcome {
    app.handle_input(&crossterm::event::Event::Key(
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE),
    ))
}

#[test]
fn r412_emptied_dictation_lets_typed_commands_run() {
    use crate::app::app_view::InputOutcome;
    use crossterm::event::KeyCode;
    for (prefix, typed) in [("/", "clear"), ("!", "git status")] {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        let _rx = r412_dictate(&mut app, "refactor the parser");
        for _ in 0..64 {
            if app.agents[&id].prompt.text().is_empty() {
                break;
            }
            r412_key(&mut app, KeyCode::Backspace);
        }
        assert_eq!(app.agents[&id].prompt.text(), "");
        assert!(
            !app.agents[&id].prompt.dictated(),
            "an emptied draft is still treated as dictated"
        );
        for ch in prefix.chars().chain(typed.chars()) {
            r412_key(&mut app, KeyCode::Char(ch));
        }
        let InputOutcome::Action(action) = r412_key(&mut app, KeyCode::Enter) else {
            panic!("Enter did not submit {prefix}{typed}");
        };
        if prefix == "!" {
            assert!(
                matches!(&action, Action::SendBashCommand(text) if text == typed),
                "typed bash command went elsewhere: {action:?}"
            );
            continue;
        }
        let effects = dispatch(action, &mut app);
        assert!(
            !effects
                .iter()
                .chain(app.pending_effects.iter())
                .any(|effect| matches!(effect, Effect::SendPrompt { .. })),
            "typed /{typed} after a deleted dictation was sent to the model"
        );
    }
}

fn r419_chord(
    app: &mut AppView,
    code: crossterm::event::KeyCode,
    modifiers: crossterm::event::KeyModifiers,
) -> crate::app::app_view::InputOutcome {
    app.handle_input(&crossterm::event::Event::Key(
        crossterm::event::KeyEvent::new(code, modifiers),
    ))
}

fn r419_empty_with(
    app: &mut AppView,
    code: crossterm::event::KeyCode,
    modifiers: crossterm::event::KeyModifiers,
) -> usize {
    let mut presses = 0;
    while !app.agents[&AgentId(0)].prompt.text().is_empty() && presses < 64 {
        r419_chord(app, code, modifiers);
        presses += 1;
    }
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), "");
    assert!(!app.agents[&AgentId(0)].prompt.dictated());
    presses
}

// Every edit that brings a dictated draft back: (name, keys that empty the box, keys that restore it).
fn r419_restores(app: &mut AppView, how: &str) {
    use crossterm::event::{KeyCode, KeyModifiers};
    let ctrl = KeyModifiers::CONTROL;
    match how {
        "Ctrl+U, Ctrl+Y" => {
            r419_chord(app, KeyCode::Char('u'), ctrl);
            r419_empty_with(app, KeyCode::Char('u'), ctrl);
            r419_chord(app, KeyCode::Char('y'), ctrl);
        }
        "Home, Ctrl+K, Ctrl+Y" => {
            r419_chord(app, KeyCode::Home, KeyModifiers::NONE);
            r419_chord(app, KeyCode::Char('k'), ctrl);
            r419_empty_with(app, KeyCode::Char('k'), ctrl);
            r419_chord(app, KeyCode::End, KeyModifiers::NONE);
            r419_chord(app, KeyCode::Char('y'), ctrl);
        }
        "Ctrl+W, Ctrl+Z" => {
            for _ in 0..r419_empty_with(app, KeyCode::Char('w'), ctrl) {
                r419_chord(app, KeyCode::Char('z'), ctrl);
            }
        }
        "Backspace, Ctrl+Z" => {
            r419_empty_with(app, KeyCode::Backspace, KeyModifiers::NONE);
            r419_chord(app, KeyCode::Char('z'), ctrl);
        }
        "Ctrl+Z, redo" => {
            r419_chord(app, KeyCode::Char('z'), ctrl);
            assert_eq!(app.agents[&AgentId(0)].prompt.text(), "");
            assert!(!app.agents[&AgentId(0)].prompt.dictated());
            r419_chord(app, KeyCode::Char('z'), KeyModifiers::ALT);
        }
        _ => unreachable!("{how}"),
    }
}

const R419_RESTORES: [&str; 5] = [
    "Ctrl+U, Ctrl+Y",
    "Home, Ctrl+K, Ctrl+Y",
    "Ctrl+W, Ctrl+Z",
    "Backspace, Ctrl+Z",
    "Ctrl+Z, redo",
];

#[test]
fn r419_a_dictated_command_brought_back_by_undo_or_yank_stays_text() {
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyModifiers};
    for how in R419_RESTORES {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        let yolo = app.agents[&id].session.is_yolo();
        let _rx = r412_dictate(&mut app, "/always-approve");
        r419_restores(&mut app, how);
        assert_eq!(app.agents[&id].prompt.text(), "always-approve", "{how}");
        assert!(
            app.agents[&id].prompt.dictated(),
            "{how}: the restored words lost their dictated mark"
        );
        let InputOutcome::Action(action) = r419_chord(&mut app, KeyCode::Enter, KeyModifiers::NONE)
        else {
            panic!("{how}: Enter did not send");
        };
        let effects = dispatch(action, &mut app);
        assert!(
            effects.iter().chain(app.pending_effects.iter()).any(|effect| matches!(effect,
                Effect::SendPrompt { text, .. } if text.as_str() == "always-approve" && text.is_dictated())),
            "{how}: the restored dictation did not go to the model as text"
        );
        assert_eq!(
            app.agents[&id].session.is_yolo(),
            yolo,
            "{how}: the restored dictation changed a mode"
        );
        assert!(
            !effects
                .iter()
                .any(|effect| matches!(effect, Effect::PersistPermissionMode { .. })),
            "{how}: the restored dictation changed the permission mode"
        );
    }
}

#[test]
fn r419_a_restored_dictation_in_bash_or_remember_mode_is_held() {
    use crate::app::agent_view::PromptInputMode;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyModifiers};
    for mode in [PromptInputMode::Bash, PromptInputMode::Remember] {
        for how in ["Ctrl+U, Ctrl+Y", "Backspace, Ctrl+Z"] {
            let mut app = test_app_with_agent();
            let id = AgentId(0);
            app.agents[&id].prompt_input_mode = mode;
            let _rx = r412_dictate(&mut app, "rm -rf build");
            r419_restores(&mut app, how);
            assert_eq!(app.agents[&id].prompt_input_mode, mode, "{mode:?} {how}");
            assert_eq!(
                app.agents[&id].prompt.text(),
                "rm -rf build",
                "{mode:?} {how}"
            );
            let outcome = r419_chord(&mut app, KeyCode::Enter, KeyModifiers::NONE);
            assert!(
                !matches!(outcome, InputOutcome::Action(_)),
                "{mode:?} {how}: the restored dictation ran on the first Enter"
            );
            assert!(
                app.agents[&id]
                    .toast
                    .as_ref()
                    .is_some_and(|(message, _)| !message.contains('\n')),
                "{mode:?} {how}: no notice"
            );
            let InputOutcome::Action(action) =
                r419_chord(&mut app, KeyCode::Enter, KeyModifiers::NONE)
            else {
                panic!("{mode:?} {how}: the second Enter did not send");
            };
            let effects = dispatch(action, &mut app);
            assert!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::SendPrompt { text, .. }
                    if text.as_str() == "rm -rf build" && text.is_dictated())),
                "{mode:?} {how}"
            );
        }
    }
}

#[test]
fn r419_typed_text_cut_and_yanked_still_runs_as_typed() {
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents[&id].active_pane = crate::views::agent::ActivePane::Prompt;
    for ch in "/always-approve".chars() {
        r412_key(&mut app, KeyCode::Char(ch));
    }
    r419_chord(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
    assert_eq!(app.agents[&id].prompt.text(), "");
    r419_chord(&mut app, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(app.agents[&id].prompt.text(), "/always-approve");
    assert!(!app.agents[&id].prompt.dictated());
    let InputOutcome::Action(action) = r419_chord(&mut app, KeyCode::Enter, KeyModifiers::NONE)
    else {
        panic!("Enter did not submit the typed command");
    };
    let effects = dispatch(action, &mut app);
    assert!(
        !effects
            .iter()
            .chain(app.pending_effects.iter())
            .any(|effect| matches!(effect, Effect::SendPrompt { .. })),
        "a typed command yanked back was sent to the model"
    );
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::PersistPermissionMode {
                canonical: "always-approve",
                ..
            }
        )),
        "a typed command yanked back did not run: {effects:?}"
    );
}

#[test]
fn r419_typing_over_a_selected_dictated_draft_makes_it_typed() {
    use crate::app::app_view::InputOutcome;
    use crossterm::event::{KeyCode, KeyModifiers};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let _rx = r412_dictate(&mut app, "refactor the parser");
    r419_chord(&mut app, KeyCode::Home, KeyModifiers::SHIFT);
    for ch in "/clear".chars() {
        r412_key(&mut app, KeyCode::Char(ch));
    }
    assert_eq!(app.agents[&id].prompt.text(), "/clear");
    assert!(
        !app.agents[&id].prompt.dictated(),
        "typed text replaced the whole draft but kept its mark"
    );
    let InputOutcome::Action(action) = r419_chord(&mut app, KeyCode::Enter, KeyModifiers::NONE)
    else {
        panic!("Enter did not submit /clear");
    };
    let effects = dispatch(action, &mut app);
    assert!(
        !effects
            .iter()
            .chain(app.pending_effects.iter())
            .any(|effect| matches!(effect, Effect::SendPrompt { .. })),
        "a typed /clear over a selected dictation was sent to the model"
    );
}

#[test]
fn r412_literal_rows_the_pager_did_not_dictate_restore_as_typed() {
    let id = AgentId(0);
    let mut app = test_app_with_agent();
    dispatch_send_prompt(
        &mut app,
        fuigo_shell::extensions::prompt_meta::PromptText::literal("/unknown-thing please".into()),
    );
    let sent = &app.agents[&id]
        .session
        .in_flight_prompt
        .as_ref()
        .unwrap()
        .text;
    assert!(sent.is_literal() && !sent.is_dictated());
    dispatch(Action::CancelTurn, &mut app);
    assert_eq!(app.agents[&id].prompt.text(), "/unknown-thing please");
    assert!(
        !app.agents[&id].prompt.dictated(),
        "a rewound typed literal row was treated as dictated"
    );

    let mut app = test_app_with_agent();
    let agent = app.agents.get_mut(&id).unwrap();
    agent.session.enqueue_prompt(String::new());
    agent.session.pending_prompts.front_mut().unwrap().text =
        fuigo_shell::extensions::prompt_meta::PromptText::literal("follow-up chip text".into());
    crate::app::dispatch::session::load::restore_prompts_held_during_load(agent);
    assert_eq!(agent.prompt.text(), "follow-up chip text");
    assert!(
        !agent.prompt.dictated(),
        "a restored typed literal row was treated as dictated"
    );
}

#[test]
fn r412_dictated_bash_or_remember_draft_stays_with_a_notice() {
    use crate::app::agent_view::PromptInputMode;
    use crate::app::app_view::InputOutcome;
    use crossterm::event::KeyCode;
    for mode in [PromptInputMode::Bash, PromptInputMode::Remember] {
        let mut app = test_app_with_agent();
        let id = AgentId(0);
        app.agents[&id].prompt_input_mode = mode;
        let _rx = r412_dictate(&mut app, "spoken words");
        let outcome = r412_key(&mut app, KeyCode::Enter);
        assert!(
            !matches!(outcome, InputOutcome::Action(_)),
            "{mode:?} submitted the dictated draft on the first Enter"
        );
        let agent = &app.agents[&id];
        assert_eq!(agent.prompt.text(), "spoken words", "{mode:?}");
        assert!(
            agent
                .toast
                .as_ref()
                .is_some_and(|(message, _)| !message.contains('\n')),
            "{mode:?} gave no one-line notice"
        );
        let InputOutcome::Action(action) = r412_key(&mut app, KeyCode::Enter) else {
            panic!("{mode:?}: the second Enter did not send");
        };
        let effects = dispatch(action, &mut app);
        assert!(
            effects
                .iter()
                .any(|effect| matches!(effect, Effect::SendPrompt { text, .. }
                if text.as_str() == "spoken words" && text.is_dictated())),
            "{mode:?}"
        );
    }
}

#[test]
fn r412_cold_start_without_an_edit_sends_the_transcript() {
    let mut app = test_app_with_agent();
    talk_enabled(&mut app);
    let id = AgentId(0);
    app.agents[&id].prompt.set_text("draft");
    dispatch(Action::EnableVoiceMode, &mut app);
    assert!(app.voice_state.pending_cold_start());

    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    let VoiceState::ColdStart { hold, target, .. } = app.voice_state else {
        unreachable!();
    };
    app.voice_begin_recording(target, hold);
    let session = app.voice_state.session().unwrap();
    dispatch(Action::VoiceStop, &mut app);
    talk_final(&mut app, session, "dictated");
    assert!(
        app.pending_effects
            .iter()
            .any(|effect| matches!(effect, Effect::SendPrompt { text, .. }
            if text.as_str() == "draft dictated" && text.is_dictated())),
        "a cold-start turn with no edit was not sent: {:?}",
        app.pending_effects
    );
}

// R-426: what the dictation of each of these puts into a blank box and so sends; none of them is a form Fuigo runs.
const R426_SPOKEN: [(&str, &str); 4] = [
    ("/always-approve", "always-approve"),
    ("! rm -rf build", "rm -rf build"),
    (" /  /x", "x"),
    ("exit", "exit."),
];

// Real keys through `handle_input`, every action they give dispatched; the actions and effects that came out.
fn r426_keys(app: &mut AppView, keys: &[crossterm::event::KeyEvent]) -> (Vec<String>, Vec<Effect>) {
    use crate::app::app_view::InputOutcome;
    let mut actions = Vec::new();
    let mut effects = Vec::new();
    for key in keys {
        if let InputOutcome::Action(action) = app.handle_input(&crossterm::event::Event::Key(*key))
        {
            actions.push(format!("{action:?}"));
            effects.extend(dispatch(action, app));
        }
        // The browse matcher answers off-thread; Enter before its answer backs out of the browse instead of accepting
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        if agent.prompt.history_search.is_active() && !agent.combined_prompt_history().is_empty() {
            agent
                .prompt
                .history_search
                .poll_until("a selection", |s| s.selected_text().is_some());
        }
    }
    effects.append(&mut app.pending_effects);
    (actions, effects)
}

fn r426_plain(codes: &[crossterm::event::KeyCode]) -> Vec<crossterm::event::KeyEvent> {
    codes
        .iter()
        .map(|&code| crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE))
        .collect()
}

fn r426_typed(text: &str) -> Vec<crossterm::event::KeyEvent> {
    let codes: Vec<_> = text
        .chars()
        .map(crossterm::event::KeyCode::Char)
        .chain([crossterm::event::KeyCode::Enter])
        .collect();
    r426_plain(&codes)
}

// A line ran: a command changed the permission mode, a shell command went out, or the app quit.
fn r426_ran(actions: &[String], effects: &[Effect]) -> bool {
    actions
        .iter()
        .any(|action| action.starts_with("SendBashCommand") || action.starts_with("Quit"))
        || effects.iter().any(|effect| {
            matches!(
                effect,
                Effect::PersistPermissionMode { .. } | Effect::SendBashCommand { .. }
            )
        })
}

// The prompt text that went to the model, through either send effect.
fn r426_sent(effects: &[Effect]) -> Option<String> {
    effects.iter().find_map(|effect| match effect {
        Effect::SendPrompt { text, .. } => Some(text.text.clone()),
        Effect::SendPromptNow { blocks, .. } => Some(
            blocks
                .iter()
                .filter_map(|block| match block {
                    acp::ContentBlock::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect(),
        ),
        _ => None,
    })
}

fn r426_idle(app: &mut AppView) {
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.state = AgentState::Idle;
    agent.session.current_prompt_id = None;
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
}

fn r426_running(app: &mut AppView) {
    app.leader_mode = false;
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.session.state = AgentState::TurnRunning;
    agent.session.current_prompt_id = Some("turn".into());
}

#[derive(Clone, Copy, Debug)]
enum R426Send {
    Normal,
    SendNow,
    Queue,
}

// Dictate `spoken` and send it the given way; what the shell received.
fn r426_dictate_and_send(app: &mut AppView, spoken: &str, how: R426Send) -> String {
    use crossterm::event::KeyCode;
    let id = AgentId(0);
    if !matches!(how, R426Send::Normal) {
        r426_running(app);
    }
    let _rx = r412_dictate(app, spoken);
    let (actions, mut effects) = match how {
        R426Send::Normal | R426Send::Queue => r426_keys(app, &r426_plain(&[KeyCode::Enter])),
        R426Send::SendNow => {
            let chord = app
                .registry
                .key_for(crate::actions::ActionId::InterjectPrompt)
                .unwrap();
            r426_keys(
                app,
                &[crossterm::event::KeyEvent::new(chord.code, chord.modifiers)],
            )
        }
    };
    assert!(
        !r426_ran(&actions, &effects),
        "{spoken} {how:?}: ran on send: {actions:?} {effects:?}"
    );
    if matches!(how, R426Send::Queue) {
        assert!(
            r426_sent(&effects).is_none(),
            "{spoken}: not queued behind the turn: {effects:?}"
        );
        assert_eq!(
            app.agents[&id].session.pending_prompts.len(),
            1,
            "{spoken}: not queued"
        );
        // The running turn ends and the queue sends its row
        effects = dispatch(
            Action::TaskComplete(TaskResult::PromptResponse {
                agent_id: id,
                result: Ok(acp::PromptResponse::new(acp::StopReason::EndTurn).meta(
                    serde_json::json!({ "promptId": "turn" })
                        .as_object()
                        .cloned(),
                )),
                http_status: None,
                verdicts: None,
                prompt_id: None,
            }),
            app,
        );
        effects.append(&mut app.pending_effects);
    }
    r426_sent(&effects)
        .unwrap_or_else(|| panic!("{spoken} {how:?}: nothing sent: {actions:?} {effects:?}"))
}

// Whatever the keys did, nothing ran and `expected` went to the model: sent now, or queued as a prompt behind a turn still settling.
fn r426_assert_to_model(
    app: &AppView,
    what: &str,
    expected: &str,
    actions: &[String],
    effects: &[Effect],
) {
    assert!(
        !r426_ran(actions, effects),
        "{what}: ran: {actions:?} {effects:?}"
    );
    let queued = app.agents[&AgentId(0)]
        .session
        .pending_prompts
        .back()
        .filter(|row| row.kind == crate::app::agent::QueueEntryKind::Prompt)
        .map(|row| row.text.text.clone());
    assert_eq!(
        r426_sent(effects).or(queued).as_deref(),
        Some(expected),
        "{what}: {actions:?} {effects:?}"
    );
}

const R426_RECALL: [crossterm::event::KeyCode; 3] = [
    crossterm::event::KeyCode::Up,
    crossterm::event::KeyCode::Enter,
    crossterm::event::KeyCode::Enter,
];

#[test]
fn r426_a_dictated_command_sent_any_way_never_runs_from_up_arrow_history() {
    for how in [R426Send::Normal, R426Send::SendNow, R426Send::Queue] {
        for (spoken, kept) in R426_SPOKEN {
            let mut app = test_app_with_agent();
            let yolo = app.agents[&AgentId(0)].session.is_yolo();
            let sent = r426_dictate_and_send(&mut app, spoken, how);
            assert_eq!(
                sent, kept,
                "{spoken} {how:?}: sent in a form Fuigo would run"
            );
            r426_idle(&mut app);
            let (actions, effects) = r426_keys(&mut app, &r426_plain(&R426_RECALL));
            r426_assert_to_model(
                &app,
                &format!("{spoken} {how:?} Up, Enter, Enter"),
                kept,
                &actions,
                &effects,
            );
            assert_eq!(
                app.agents[&AgentId(0)].session.is_yolo(),
                yolo,
                "{spoken} {how:?}"
            );
        }
    }
}

#[test]
fn r426_a_dictated_command_sent_any_way_never_runs_after_rewind() {
    use crossterm::event::KeyCode;
    for how in [R426Send::Normal, R426Send::SendNow, R426Send::Queue] {
        for (spoken, kept) in R426_SPOKEN {
            let mut app = test_app_with_agent();
            let id = AgentId(0);
            app.current_ui.confirm_before_rewind = Some(false);
            let sent = r426_dictate_and_send(&mut app, spoken, how);
            r426_idle(&mut app);
            {
                // The shell's echo gives the sent prompt its index
                let agent = app.agents.get_mut(&id).unwrap();
                let last = (0..agent.scrollback.len())
                    .rev()
                    .find(|&i| {
                        matches!(
                            agent.scrollback.get(i).unwrap().block,
                            RenderBlock::UserPrompt(_)
                        )
                    })
                    .expect("the sent prompt");
                if let RenderBlock::UserPrompt(block) =
                    &mut agent.scrollback.get_mut(last).unwrap().block
                {
                    block.prompt_index = Some(0);
                }
                agent.scrollback.prepare_layout(80, 40);
            }
            let (_, effects) = r426_keys(&mut app, &r426_typed("/rewind"));
            assert!(
                effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::FetchRewindPoints { .. })),
                "{spoken} {how:?}: /rewind did not ask for its points: {effects:?}"
            );
            dispatch(
                Action::TaskComplete(TaskResult::RewindPointsLoaded {
                    agent_id: id,
                    points: vec![crate::views::rewind::RewindPointInfo {
                        prompt_index: 0,
                        created_at: String::new(),
                        num_file_snapshots: 0,
                        prompt_preview: Some(sent.clone()),
                        has_file_changes: false,
                        shell_files: 0,
                        shell_unknown: false,
                        shell_note: None,
                    }],
                    undo_available: false,
                }),
                &mut app,
            );
            let (_, effects) = r426_keys(&mut app, &r426_plain(&[KeyCode::Enter]));
            assert!(
                effects.iter().any(|effect| matches!(
                    effect,
                    Effect::RewindExecute {
                        target_prompt_index: 0,
                        ..
                    }
                )),
                "{spoken} {how:?}: Enter did not rewind: {effects:?}"
            );
            // The shell answers the preview, the pager executes, and the shell gives back the stored text of the prompt it rewound
            for _ in 0..2 {
                dispatch(
                    Action::TaskComplete(TaskResult::RewindExecuteComplete {
                        agent_id: id,
                        response: crate::views::rewind::RewindResponse {
                            success: true,
                            target_prompt_index: 0,
                            reverted_files: vec![],
                            clean_files: vec![],
                            conflicts: vec![],
                            error: None,
                            mode: Some("conversation_only".into()),
                            prompt_text: Some(sent.clone()),
                            context_tokens: None,
                            not_restored: vec![],
                            head_moved: None,
                            unchecked: vec![],
                            deleted_files: vec![],
                            undo_available: false,
                            no_undo: vec![],
                        },
                    }),
                    &mut app,
                );
            }
            assert!(
                app.agents[&id].rewind_state.is_none(),
                "{spoken} {how:?}: rewind did not finish"
            );
            assert_eq!(app.agents[&id].prompt.text(), kept, "{spoken} {how:?}");
            r426_idle(&mut app);
            let (actions, effects) = r426_keys(&mut app, &r426_plain(&[KeyCode::Enter]));
            r426_assert_to_model(
                &app,
                &format!("{spoken} {how:?} rewound, Enter"),
                kept,
                &actions,
                &effects,
            );
        }
    }
}

#[test]
fn r426_a_dictated_command_sent_any_way_never_runs_from_the_history_file_after_a_restart() {
    for how in [R426Send::Normal, R426Send::SendNow, R426Send::Queue] {
        for (spoken, kept) in R426_SPOKEN {
            let mut first = test_app_with_agent();
            // The shell writes the text it received to its history file
            let stored = r426_dictate_and_send(&mut first, spoken, how);
            let mut app = test_app_with_agent();
            let id = AgentId(0);
            let yolo = app.agents[&id].session.is_yolo();
            dispatch(
                Action::TaskComplete(TaskResult::PromptHistoryLoaded {
                    agent_id: id,
                    prompts: vec![stored],
                }),
                &mut app,
            );
            r426_idle(&mut app);
            let (actions, effects) = r426_keys(&mut app, &r426_plain(&R426_RECALL));
            r426_assert_to_model(
                &app,
                &format!("{spoken} {how:?} restart, Up, Enter, Enter"),
                kept,
                &actions,
                &effects,
            );
            assert_eq!(app.agents[&id].session.is_yolo(), yolo, "{spoken} {how:?}");
        }
    }
}

// Streaming dictation with `spoken` on screen as the live preview.
fn r426_live_preview(
    spoken: &str,
) -> (
    AppView,
    tokio::sync::mpsc::Receiver<fuigo_voice::VoiceCommand>,
) {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.voice_config.stt_mode = fuigo_voice::SttMode::Streaming;
    app.agents[&id].active_pane = crate::views::agent::ActivePane::Prompt;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().unwrap();
    crate::voice::handle_voice_event(
        &mut app,
        fuigo_voice::VoiceEvent::InterimTranscript {
            session,
            text: spoken.into(),
        },
    );
    (app, rx)
}

#[test]
fn r426_a_spoken_command_committed_from_the_live_preview_is_text() {
    for (spoken, kept) in R426_SPOKEN {
        // Enter commits the preview into the box and sends it
        let (mut app, _rx) = r426_live_preview(spoken);
        let (actions, effects) =
            r426_keys(&mut app, &r426_plain(&[crossterm::event::KeyCode::Enter]));
        r426_assert_to_model(
            &app,
            &format!("{spoken} preview, Enter"),
            kept,
            &actions,
            &effects,
        );
        // A send with the preview still live (mouse send, follow-up chip) merges what landed into what it sends
        let (mut app, _rx) = r426_live_preview(spoken);
        let effects = dispatch(Action::SendPrompt("".into()), &mut app);
        r426_assert_to_model(
            &app,
            &format!("{spoken} preview, send"),
            kept,
            &[],
            &effects,
        );
    }
}

#[test]
fn r426_a_second_fragment_after_an_empty_first_one_is_still_cleaned() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents[&id].active_pane = crate::views::agent::ActivePane::Prompt;
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().unwrap();
    app.voice_stop_keeping_final();
    talk_final(&mut app, session, " / ! ");
    assert_eq!(
        app.agents[&id].prompt.text(),
        "",
        "nothing remained, so the box is unchanged"
    );
    assert!(!app.agents[&id].prompt.dictated());
    talk_final(&mut app, session, "/always-approve");
    assert_eq!(app.agents[&id].prompt.text(), "always-approve");
    crate::voice::handle_voice_event(&mut app, fuigo_voice::VoiceEvent::SessionEnded { session });
    let (actions, effects) = r426_keys(&mut app, &r426_plain(&[crossterm::event::KeyCode::Enter]));
    r426_assert_to_model(
        &app,
        "second fragment",
        "always-approve",
        &actions,
        &effects,
    );
}

#[test]
fn r426_dictation_into_the_dashboard_boxes_is_cleaned_the_same_way() {
    use crate::views::dashboard::DashboardRowId;
    use crate::views::dashboard::peek::{PeekFields, PeekPanelState};
    let id = AgentId(0);
    for target in [
        VoiceTarget::DashboardDispatch,
        VoiceTarget::DashboardPeekReply(id),
    ] {
        for (spoken, kept) in R426_SPOKEN {
            let mut app = test_app_with_agent();
            app.active_view = ActiveView::AgentDashboard;
            ensure_dashboard_state(&mut app);
            if let VoiceTarget::DashboardPeekReply(rec) = target {
                app.dashboard.as_mut().unwrap().peek = Some(PeekPanelState::new(
                    DashboardRowId::TopLevel(rec),
                    PeekFields {
                        label: "l".into(),
                        time_ago: "1m".into(),
                        response_type: "Response".into(),
                        last_user_message: None,
                        question: None,
                        options: vec![],
                        request_id: None,
                        reject_option: None,
                    },
                ));
            }
            let box_text = |app: &AppView| {
                let dashboard = app.dashboard.as_ref().unwrap();
                match target {
                    VoiceTarget::DashboardPeekReply(_) => dashboard.peek_reply.text().to_owned(),
                    _ => dashboard.dispatch.text().to_owned(),
                }
            };
            // A final transcript
            app.voice_state = VoiceState::Stopping {
                submit_snapshot: None,
                session: 1,
                target,
                interim: None,
            };
            talk_final(&mut app, 1, spoken);
            assert_eq!(box_text(&app), kept, "{target:?} final");
            // A live preview committed by a submit, which merges what landed into what it sends
            if let Some(dashboard) = app.dashboard.as_mut() {
                dashboard.dispatch.set_text("");
                dashboard.peek_reply.set_text("");
            }
            app.voice_state = VoiceState::Recording {
                submit_snapshot: None,
                session: 2,
                hold: false,
                target,
                interim: Some(spoken.into()),
            };
            assert_eq!(
                crate::voice::commit_interim_into_prompt(&mut app).as_deref(),
                Some(kept)
            );
            assert_eq!(box_text(&app), kept, "{target:?} interim");
        }
    }
}

#[test]
fn r426_typed_commands_and_shell_lines_still_run_and_are_recalled_as_on_main() {
    for typed in ["/always-approve", "!git status"] {
        let mut app = test_app_with_agent();
        r426_idle(&mut app);
        let (actions, effects) = r426_keys(&mut app, &r426_typed(typed));
        assert!(
            r426_ran(&actions, &effects),
            "{typed}: did not run when typed"
        );
        r426_idle(&mut app);
        let (actions, effects) = r426_keys(&mut app, &r426_plain(&R426_RECALL));
        assert!(
            r426_ran(&actions, &effects),
            "{typed}: Up, Enter, Enter no longer runs a typed line: {actions:?} {effects:?}"
        );
    }
}

#[test]
fn r426_dictation_after_a_typed_slash_is_appended_as_before() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    r426_idle(&mut app);
    r426_keys(
        &mut app,
        &r426_plain(&[crossterm::event::KeyCode::Char('/')]),
    );
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().unwrap();
    app.voice_stop_keeping_final();
    talk_final(&mut app, session, "/always-approve");
    assert_eq!(app.agents[&id].prompt.text(), "/ /always-approve");
    assert!(app.agents[&id].prompt.dictated());
}

#[test]
fn r426_ordinary_dictation_is_unchanged() {
    let mut app = test_app_with_agent();
    let spoken = "look at /usr/bin and/or this!";
    let _rx = r412_dictate(&mut app, spoken);
    assert_eq!(app.agents[&AgentId(0)].prompt.text(), spoken);
    let (actions, effects) = r426_keys(&mut app, &r426_plain(&[crossterm::event::KeyCode::Enter]));
    r426_assert_to_model(&app, "ordinary", spoken, &actions, &effects);
}

// R-426 notes: image chips alone count as blank for the cleaning, and a send key whose live preview lands nothing is used up.
#[test]
fn r426_speech_after_only_an_image_chip_is_cleaned_and_the_chip_stays() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents
        .get_mut(&id)
        .unwrap()
        .prompt
        .insert_image(crate::prompt_images::PastedImage {
            element_id: fuigo_ratatui_textarea::ElementId::from_raw(0),
            display_number: 0,
            mime_type: "image/png".into(),
            dimensions: Some((100, 80)),
            byte_len: 2048,
            encoded_bytes: Some(vec![0u8; 16].into()),
            source_path: None,
            staged_temp_path: None,
            session_image_path: None,
            preview: crate::prompt_images::PromptImagePreview::default(),
        })
        .unwrap();
    app.agents[&id].active_pane = crate::views::agent::ActivePane::Prompt;
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    app.voice_cmd_tx = Some(tx);
    app.voice_begin_recording(VoiceTarget::Agent(id), false);
    let session = app.voice_state.session().unwrap();
    app.voice_stop_keeping_final();
    talk_final(&mut app, session, "/btw question");
    assert_eq!(app.agents[&id].prompt.text(), "[Image #1] btw question");
    assert_eq!(app.agents[&id].prompt.images.len(), 1, "the chip stays");
}

#[test]
fn r426_an_enter_whose_preview_lands_nothing_is_used_up() {
    use crossterm::event::KeyCode;
    let id = AgentId(0);
    let enter = r426_plain(&[KeyCode::Enter]);
    // Control: no preview, an empty box and a queued row: Enter sends the row now
    let mut app = test_app_with_agent();
    r426_running(&mut app);
    app.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued".into());
    let (actions, effects) = r426_keys(&mut app, &enter);
    assert!(
        r426_queued_went_out(&actions, &effects),
        "the control must send the queued row now: {actions:?} {effects:?}"
    );
    // A preview of only `/` lands nothing: the Enter is used up and the row stays queued
    let (mut app, _rx) = r426_live_preview("/");
    r426_running(&mut app);
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued".into());
    let (actions, effects) = r426_keys(&mut app, &enter);
    assert!(
        actions.is_empty() && r426_sent(&effects).is_none(),
        "{actions:?} {effects:?}"
    );
    assert_eq!(
        app.agents[&id].session.pending_prompts.len(),
        1,
        "the row must stay queued"
    );
}

// A mouse send (no key) with a preview that lands nothing never sends a queued row: the empty-box rule is key-only.
#[test]
fn r426_a_mouse_send_whose_preview_lands_nothing_sends_no_queued_row() {
    let id = AgentId(0);
    let (mut app, _rx) = r426_live_preview("/");
    r426_running(&mut app);
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued".into());
    let effects = dispatch(Action::SendPrompt("".into()), &mut app);
    assert!(r426_sent(&effects).is_none(), "{effects:?}");
    let rows: Vec<_> = app.agents[&id]
        .session
        .pending_prompts
        .iter()
        .map(|row| row.text.text.clone())
        .collect();
    assert_eq!(
        rows,
        ["queued"],
        "the queued row stays, and no blank row joins it"
    );
}

// A blank send enqueues nothing and sends nothing, idle or running.
#[test]
fn r426_a_blank_send_after_a_dead_preview_queues_and_sends_nothing_when_idle() {
    let id = AgentId(0);
    let (mut app, _rx) = r426_live_preview("/");
    r426_idle(&mut app);
    let effects = dispatch(Action::SendPrompt("".into()), &mut app);
    assert!(r426_sent(&effects).is_none(), "{effects:?}");
    assert!(app.agents[&id].session.pending_prompts.is_empty());
}

// R-426 round 2: a preview over an empty multiline box lands first. Bare Enter never sends the queue or cancels the turn.
// The queued row's text went out, as an action or as an effect.
fn r426_queued_went_out(actions: &[String], effects: &[Effect]) -> bool {
    actions.iter().any(|action| action.contains("queued"))
        || r426_sent(effects).is_some_and(|text| text == "queued")
}

fn r426_multiline_running_with_a_queued_row(app: &mut AppView) {
    r426_running(app);
    let agent = app.agents.get_mut(&AgentId(0)).unwrap();
    agent.active_pane = crate::views::agent::ActivePane::Prompt;
    agent.multiline_mode = true;
    agent.session.enqueue_prompt("queued".into());
}

#[test]
fn r426_multiline_bare_enter_over_a_preview_that_lands_nothing_is_used_up() {
    use crossterm::event::KeyCode;
    let id = AgentId(0);
    let enter = r426_plain(&[KeyCode::Enter]);
    // Control: no preview, an empty multiline box, a queued row: Enter still sends the row now
    let mut app = test_app_with_agent();
    r426_multiline_running_with_a_queued_row(&mut app);
    let (actions, effects) = r426_keys(&mut app, &enter);
    assert!(
        r426_queued_went_out(&actions, &effects),
        "the control must send the queued row now: {actions:?} {effects:?}"
    );
    // A preview of only `/` lands nothing: the Enter is used up
    let (mut app, _rx) = r426_live_preview("/");
    r426_multiline_running_with_a_queued_row(&mut app);
    let (actions, effects) = r426_keys(&mut app, &enter);
    assert!(
        actions.is_empty() && r426_sent(&effects).is_none(),
        "{actions:?} {effects:?}"
    );
    let agent = &app.agents[&id];
    assert!(
        agent.session.state.is_turn_running(),
        "the turn must not be cancelled"
    );
    assert_eq!(
        agent.session.pending_prompts.len(),
        1,
        "the row must stay queued"
    );
    assert_eq!(agent.prompt.text(), "");
}

#[test]
fn r426_multiline_bare_enter_over_a_preview_that_lands_text_adds_the_newline_and_sends_nothing() {
    use crossterm::event::KeyCode;
    let id = AgentId(0);
    let (mut app, _rx) = r426_live_preview("hello there");
    r426_multiline_running_with_a_queued_row(&mut app);
    let (actions, effects) = r426_keys(&mut app, &r426_plain(&[KeyCode::Enter]));
    assert!(
        actions.is_empty() && r426_sent(&effects).is_none(),
        "{actions:?} {effects:?}"
    );
    let agent = &app.agents[&id];
    assert!(
        agent.session.state.is_turn_running(),
        "the turn must not be cancelled"
    );
    assert_eq!(
        agent.session.pending_prompts.len(),
        1,
        "the row must stay queued"
    );
    assert_eq!(agent.prompt.text(), "hello there\n");
}

// The send-now chord, as the registry binds it in this environment, with and without a live preview.
#[test]
fn r426_send_now_chord_sends_the_queued_row_without_a_preview_and_not_over_a_dead_preview() {
    let id = AgentId(0);
    let chord_of = |app: &AppView| {
        let chord = app
            .registry
            .key_for(crate::actions::ActionId::InterjectPrompt)
            .unwrap();
        crossterm::event::KeyEvent::new(chord.code, chord.modifiers)
    };
    let mut app = test_app_with_agent();
    r426_running(&mut app);
    app.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued".into());
    let chord = chord_of(&app);
    let (actions, effects) = r426_keys(&mut app, &[chord]);
    assert!(
        r426_queued_went_out(&actions, &effects),
        "the control must send the queued row now with {chord:?}: {actions:?} {effects:?}"
    );
    let (mut app, _rx) = r426_live_preview("/");
    r426_running(&mut app);
    app.agents
        .get_mut(&id)
        .unwrap()
        .session
        .enqueue_prompt("queued".into());
    let chord = chord_of(&app);
    let (actions, effects) = r426_keys(&mut app, &[chord]);
    assert!(
        actions.is_empty() && r426_sent(&effects).is_none(),
        "{actions:?} {effects:?}"
    );
    assert_eq!(app.agents[&id].session.pending_prompts.len(), 1);
}

// A card that owns Enter gets it even when the preview lands nothing; the control shows the card does take that Enter.
#[test]
fn r426_a_card_that_owns_enter_gets_it_when_the_preview_lands_nothing() {
    use crossterm::event::KeyCode;
    let id = AgentId(0);
    let card = |app: &mut AppView| {
        let question = fuigo_tools::implementations::fuigo_build::ask_user_question::Question {
            question: "Which?".into(),
            options: ["Alpha", "Beta"]
                .into_iter()
                .map(|label| {
                    fuigo_tools::implementations::fuigo_build::ask_user_question::QuestionOption {
                        label: label.into(),
                        description: "why".into(),
                        preview: None,
                        id: None,
                    }
                })
                .collect(),
            multi_select: Some(false),
            id: None,
        };
        app.agents.get_mut(&id).unwrap().question_view =
            Some(crate::views::question_view::QuestionViewState::new(
                "tc-card".into(),
                vec![question],
                Default::default(),
            ));
    };
    let seen = |app: &AppView, actions: &[String]| {
        (
            actions.to_vec(),
            format!("{:?}", app.agents[&id].question_view),
        )
    };
    let enter = r426_plain(&[KeyCode::Enter]);
    let mut app = test_app_with_agent();
    card(&mut app);
    let before = seen(&app, &[]);
    let (actions, _) = r426_keys(&mut app, &enter);
    assert_ne!(
        seen(&app, &actions),
        before,
        "the control: the card takes Enter"
    );
    let (mut app, _rx) = r426_live_preview("/");
    card(&mut app);
    let before = seen(&app, &[]);
    let (actions, _) = r426_keys(&mut app, &enter);
    assert_ne!(
        seen(&app, &actions),
        before,
        "the card must get the Enter, not the preview"
    );
}

// R-426 round 2 notes. 1: a dead preview swallows Enter only where it would have reached the dictated box.
#[test]
fn r426_a_dead_preview_does_not_swallow_enter_meant_for_the_queue_pane() {
    let id = AgentId(0);
    let on_the_queue = |app: &mut AppView| {
        r426_running(app);
        let agent = app.agents.get_mut(&id).unwrap();
        agent.session.enqueue_prompt("queued".into());
        agent.sync_queue_pane();
        agent.set_active_pane(crate::views::agent::ActivePane::Queue, true);
        let row = agent.session.pending_prompts[0].id;
        agent.queue.list_state.select_by_id(row);
    };
    let editing = |app: &AppView| {
        matches!(
            app.agents[&id].prompt_mode,
            crate::app::agent_view::PromptMode::EditingQueued { .. }
        )
    };
    let enter = r426_plain(&[crossterm::event::KeyCode::Enter]);
    let mut app = test_app_with_agent();
    on_the_queue(&mut app);
    r426_keys(&mut app, &enter);
    assert!(
        editing(&app),
        "the control: Enter on the queue pane edits the row"
    );
    let (mut app, _rx) = r426_live_preview("/");
    on_the_queue(&mut app);
    r426_keys(&mut app, &enter);
    assert!(
        editing(&app),
        "the queue pane must get the Enter, not the dead preview"
    );
}

// 2: an open slash menu owns Enter; the commit would close it.
#[test]
fn r426_a_live_preview_does_not_close_an_open_slash_menu_on_enter() {
    let id = AgentId(0);
    // Control: without a preview the same keys open the menu.
    let mut control = test_app_with_agent();
    control.agents.get_mut(&id).unwrap().active_pane = crate::views::agent::ActivePane::Prompt;
    r426_keys(
        &mut control,
        &r426_plain(&[crossterm::event::KeyCode::Char('/')]),
    );
    assert!(
        control.agents[&id].prompt.any_dropdown_open(),
        "the control opens the menu"
    );
    let (mut app, _rx) = r426_live_preview("hello there");
    r426_keys(
        &mut app,
        &r426_plain(&[crossterm::event::KeyCode::Char('/')]),
    );
    assert!(
        app.agents[&id].prompt.any_dropdown_open(),
        "the menu is open"
    );
    // The hook alone, before the menu's own Enter handling: it leaves the preview and the menu as they are.
    let enter = crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::NONE,
    );
    assert!(!app.maybe_commit_voice_interim_before_submit_key(&enter));
    assert_eq!(app.voice_interim(), Some("hello there"));
    assert_eq!(app.agents[&id].prompt.text(), "/");
    assert!(app.agents[&id].prompt.any_dropdown_open());
    // And through the real key path the words are not committed under the menu.
    r426_keys(&mut app, &r426_plain(&[crossterm::event::KeyCode::Enter]));
    assert!(
        !app.agents[&id].prompt.text().contains("hello"),
        "the preview was committed under the menu: {:?}",
        app.agents[&id].prompt.text()
    );
}

// 3: only bare Enter and Shift/Alt+Enter commit; another Enter chord is not a send key.
#[test]
fn r426_an_enter_chord_that_is_not_a_send_key_leaves_the_preview_alone() {
    let (mut app, _rx) = r426_live_preview("/");
    r426_multiline_running_with_a_queued_row(&mut app);
    let chord = crossterm::event::KeyEvent::new(
        crossterm::event::KeyCode::Enter,
        crossterm::event::KeyModifiers::SUPER,
    );
    let (actions, effects) = r426_keys(&mut app, &[chord]);
    assert_eq!(
        app.voice_interim(),
        Some("/"),
        "the chord must not commit the preview"
    );
    // The chord is not a send-now either: nothing goes out, the turn runs on and the row stays queued.
    assert!(
        r426_sent(&effects).is_none() && !actions.iter().any(|a| a.contains("queued")),
        "{actions:?} {effects:?}"
    );
    let agent = &app.agents[&AgentId(0)];
    assert!(agent.session.state.is_turn_running());
    assert_eq!(agent.session.pending_prompts.len(), 1);
}
