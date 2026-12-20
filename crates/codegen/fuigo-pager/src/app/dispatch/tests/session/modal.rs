//! Tests for session-related modals (extensions, /new worktree question)
//! and session close helpers shared with the dashboard.

use super::*;
use crate::app::app_view::InputOutcome;

#[test]
fn skills_query_seeds_picker() {
    let mut app = test_app_with_agent();
    dispatch(Action::SendPrompt("/skills fix ci".into()), &mut app);
    let modal = app.agents[&AgentId(0)].extensions_modal.as_ref().unwrap();
    assert_eq!(
        modal.active_tab,
        crate::views::extensions_modal::ExtensionsTab::Skills
    );
    assert_eq!(modal.picker_state.query(), "fix ci");
}

#[test]
fn open_extensions_modal_no_session_sets_flag_no_fetches() {
    use crate::views::extensions_modal::ExtensionsTab;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.session_id = None;
    let effects = dispatch(
        Action::OpenExtensionsModal {
            tab: ExtensionsTab::Hooks,
            query: String::new(),
            trigger: fuigo_telemetry::events::ExtensionsModalTrigger::SlashCommand,
        },
        &mut app,
    );
    assert_eq!(count_extension_fetches(&effects), 0);
    assert!(app.agents[&id].pending_extensions_fetch);
    assert!(app.agents[&id].extensions_modal.is_some());
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::CreateSession { .. })),
        "opening the modal must not create a session, got {effects:?}"
    );
}

#[test]
fn open_extensions_modal_with_session_emits_fetches_no_flag() {
    use crate::views::extensions_modal::ExtensionsTab;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let effects = dispatch(
        Action::OpenExtensionsModal {
            tab: ExtensionsTab::Hooks,
            query: String::new(),
            trigger: fuigo_telemetry::events::ExtensionsModalTrigger::SlashCommand,
        },
        &mut app,
    );
    assert_eq!(count_extension_fetches(&effects), 5);
    assert!(!app.agents[&id].pending_extensions_fetch);
}

#[test]
fn open_extensions_modal_with_session_resets_stale_flag() {
    use crate::views::extensions_modal::ExtensionsTab;
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().pending_extensions_fetch = true;
    let effects = dispatch(
        Action::OpenExtensionsModal {
            tab: ExtensionsTab::Hooks,
            query: String::new(),
            trigger: fuigo_telemetry::events::ExtensionsModalTrigger::SlashCommand,
        },
        &mut app,
    );
    assert_eq!(count_extension_fetches(&effects), 5);
    assert!(!app.agents[&id].pending_extensions_fetch);
}

#[test]
fn reload_skills_marks_both_lists_loading_and_refetches() {
    use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab, TabDataState};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    let mut modal = ExtensionsModalState::new(ExtensionsTab::Workflows);
    modal.skills_data = TabDataState::Loaded(vec![]);
    modal.workflows_data = TabDataState::Loaded(vec![]);
    app.agents.get_mut(&id).unwrap().extensions_modal = Some(modal);

    let effects = dispatch(Action::ReloadSkills, &mut app);

    // The router arm is the sole owner of the Loading transitions; the modal key handler only emits the action
    let modal = app.agents[&id].extensions_modal.as_ref().unwrap();
    assert!(matches!(modal.skills_data, TabDataState::Loading));
    assert!(matches!(modal.workflows_data, TabDataState::Loading));
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchSkillsList { .. })),
        "reload must refetch skills, got {effects:?}"
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchWorkflowsList { .. })),
        "reload must refetch workflows, got {effects:?}"
    );
}

#[test]
fn reload_skills_without_session_keeps_loaded_state() {
    use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab, TabDataState};
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    app.agents.get_mut(&id).unwrap().session.session_id = None;
    let mut modal = ExtensionsModalState::new(ExtensionsTab::Workflows);
    modal.skills_data = TabDataState::Loaded(vec![]);
    modal.workflows_data = TabDataState::Loaded(vec![]);
    app.agents.get_mut(&id).unwrap().extensions_modal = Some(modal);

    let effects = dispatch(Action::ReloadSkills, &mut app);

    // Nothing can fetch without a session, so nothing may flip to Loading; a stranded spinner would make repeat presses no-ops
    assert!(effects.is_empty(), "got {effects:?}");
    let modal = app.agents[&id].extensions_modal.as_ref().unwrap();
    assert!(matches!(modal.skills_data, TabDataState::Loaded(_)));
    assert!(matches!(modal.workflows_data, TabDataState::Loaded(_)));
}

#[test]
fn session_created_with_flag_but_modal_closed_clears_flag_no_fetches() {
    let mut app = test_app_with_agent();
    let id = AgentId(0);
    {
        let a = app.agents.get_mut(&id).unwrap();
        a.session.session_id = None;
        a.pending_extensions_fetch = true;
        a.extensions_modal = None;
    }
    let effects = dispatch(
        Action::TaskComplete(TaskResult::SessionCreated {
            agent_id: id,
            session_id: acp::SessionId::new("s"),
            models: None,
            scheduler_background_loops: None,
        }),
        &mut app,
    );
    assert_eq!(count_extension_fetches(&effects), 0);
    assert!(!app.agents[&id].pending_extensions_fetch);
}

// ── /new dispatcher tests ─────────────────────────────────────────────

#[test]
fn dispatch_new_session_opens_question_modal_in_git_repo() {
    let mut app = new_session_test_app();
    app.new_session_worktree_mode = crate::app::app_view::WorktreeMode::Ask;
    let effects = dispatch(Action::NewSession, &mut app);
    assert!(effects.is_empty(), "no effects until modal answered");
    // No new agent yet (creation is deferred until modal answered).
    assert_eq!(app.agents.len(), 1);
    let qv = app.agents[&AgentId(0)]
        .question_view
        .as_ref()
        .expect("modal must be open");
    match qv.local_kind.as_ref().expect("local_kind must be set") {
        crate::views::question_view::LocalQuestionKind::NewSession => {}
        other => panic!("expected NewSession, got {other:?}"),
    }
    assert_eq!(
        qv.questions[0].options.len(),
        4,
        "modal must offer exactly 4 options (Yes/No/Always/Never)"
    );
    let labels: Vec<&str> = qv.questions[0]
        .options
        .iter()
        .map(|o| o.label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["Yes", "No", "Always worktree", "Never worktree"]
    );
}

#[test]
fn dispatch_new_session_skips_modal_in_non_git_repo() {
    // current_branch stays None (no git repo), so no modal opens and dispatch goes straight to dispatch_new_session_inner
    let mut app = test_app_with_agent();
    let effects = dispatch(Action::NewSession, &mut app);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::CreateSession { .. })),
        "non-git path must emit CreateSession, got {effects:?}"
    );
    assert!(
        app.agents.values().all(|a| a.question_view.is_none()),
        "non-git path must not open the modal"
    );
}

// ── Session close (shared with dashboard) ─────────────────────────────

#[test]
fn close_inactive_agent_drops_it() {
    let mut app = three_agent_app();
    let effects = dispatch_sessions_confirm_close(&mut app, AgentId(2));
    assert!(
        effects
            .iter()
            .all(|e| matches!(e, Effect::UnregisterActiveSession { .. }))
    );
    assert!(!app.agents.contains_key(&AgentId(2)));
    assert_eq!(app.agents.len(), 2);
}

/// 50.8: closing a tab that is mid-turn drops the prompts queued behind that turn; none of them is sent.
#[test]
fn closing_a_busy_tab_sends_none_of_its_queued_prompts() {
    let mut app = three_agent_app();
    {
        let agent = app.agents.get_mut(&AgentId(2)).unwrap();
        agent.session.state = AgentState::TurnRunning;
    }
    enqueue_local(&mut app, AgentId(2), "queued one");
    enqueue_local(&mut app, AgentId(2), "queued two");
    let effects = dispatch_sessions_confirm_close(&mut app, AgentId(2));
    assert!(!app.agents.contains_key(&AgentId(2)));
    assert!(
        effects
            .iter()
            .all(|e| matches!(e, Effect::UnregisterActiveSession { .. })),
        "closing must not send a queued prompt, got {effects:?}"
    );
}

#[test]
fn close_agent_releases_retained_memory() {
    use crate::memory_release::test_support;
    test_support::install_counting_hook();

    let mut app = three_agent_app();

    // Dropping a real AgentView (scrollback, caches, child views) purges
    let before = test_support::calls();
    dispatch_sessions_confirm_close(&mut app, AgentId(2));
    assert!(!app.agents.contains_key(&AgentId(2)));
    assert_eq!(
        test_support::calls(),
        before + 1,
        "dropping the closed AgentView must purge retained pages"
    );

    // Closing an unknown agent drops nothing, so no purge
    let before = test_support::calls();
    dispatch_sessions_confirm_close(&mut app, AgentId(999));
    assert_eq!(
        test_support::calls(),
        before,
        "a no-op close must not purge"
    );
}

#[test]
fn close_clears_forked_from_on_surviving_children() {
    let mut app = three_agent_app();
    set_forked_from(&mut app, AgentId(2), AgentId(1));
    dispatch_sessions_confirm_close(&mut app, AgentId(1));
    assert!(
        app.agents[&AgentId(2)].session.forked_from.is_none(),
        "stale forked_from pointer must be cleared after parent close"
    );
}

#[test]
fn close_only_agent_is_refused_with_toast() {
    let mut app = test_app_with_agent();
    let agents_before = app.agents.len();
    dispatch_sessions_confirm_close(&mut app, AgentId(0));
    assert_eq!(
        app.agents.len(),
        agents_before,
        "the only agent must NOT be closed"
    );
}

#[test]
fn close_unknown_agent_is_silent_noop() {
    let mut app = three_agent_app();
    let agents_before = app.agents.len();
    dispatch_sessions_confirm_close(&mut app, AgentId(999));
    assert_eq!(app.agents.len(), agents_before);
}

#[test]
fn close_only_agent_short_circuits_before_reaching_welcome_fallback() {
    let mut app = test_app_with_agent();
    assert!(matches!(app.active_view, ActiveView::Agent(id) if id == AgentId(0)));
    dispatch_sessions_confirm_close(&mut app, AgentId(0));
    assert!(matches!(app.active_view, ActiveView::Agent(id) if id == AgentId(0)));
    assert!(app.agents.contains_key(&AgentId(0)));
}

#[test]
fn close_does_not_disturb_unrelated_forked_from_pointers() {
    let mut app = three_agent_app();
    set_forked_from(&mut app, AgentId(1), AgentId(0));
    set_forked_from(&mut app, AgentId(2), AgentId(0));
    dispatch_sessions_confirm_close(&mut app, AgentId(1));
    assert_eq!(
        app.agents[&AgentId(2)].session.forked_from,
        Some(AgentId(0)),
        "unrelated forked_from must NOT be cleared"
    );
}

fn count_marketplace_fetches(effects: &[Effect]) -> usize {
    effects
        .iter()
        .filter(|e| matches!(e, Effect::FetchMarketplaceList { .. }))
        .count()
}

fn success_outcome() -> fuigo_hooks_plugins_types::ActionOutcome {
    fuigo_hooks_plugins_types::ActionOutcome {
        status: fuigo_hooks_plugins_types::OutcomeStatus::Success,
        message: "ok".into(),
        requires_reload: false,
        requires_restart: false,
    }
}

fn empty_marketplace_response() -> fuigo_hooks_plugins_types::MarketplaceListResponse {
    fuigo_hooks_plugins_types::MarketplaceListResponse { sources: vec![] }
}

#[test]
fn marketplace_fetch_coalesces_while_inflight() {
    use crate::views::extensions_modal::ExtensionsTab;
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    let effects = dispatch(
        Action::OpenExtensionsModal {
            tab: ExtensionsTab::Marketplace,
            query: String::new(),
            trigger: fuigo_telemetry::events::ExtensionsModalTrigger::SlashCommand,
        },
        &mut app,
    );
    assert_eq!(count_marketplace_fetches(&effects), 1);

    // A successful action while the open-fetch is still in flight must not stack a second scan; it queues one refetch instead
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PluginsActionResult {
            agent_id: id,
            result: Ok(success_outcome()),
        }),
        &mut app,
    );
    assert_eq!(count_marketplace_fetches(&effects), 0);
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, Effect::FetchHooksList { .. })),
        "non-marketplace refetches still fire"
    );

    // When the in-flight fetch lands, the queued refetch fires exactly once.
    let effects = dispatch(
        Action::TaskComplete(TaskResult::MarketplaceListLoaded {
            agent_id: id,
            result: Ok(empty_marketplace_response()),
        }),
        &mut app,
    );
    assert_eq!(count_marketplace_fetches(&effects), 1);

    // And the queue drains: the refetch landing issues nothing further.
    let effects = dispatch(
        Action::TaskComplete(TaskResult::MarketplaceListLoaded {
            agent_id: id,
            result: Ok(empty_marketplace_response()),
        }),
        &mut app,
    );
    assert_eq!(count_marketplace_fetches(&effects), 0);
}

#[test]
fn marketplace_fetch_fires_immediately_when_idle() {
    use crate::views::extensions_modal::ExtensionsTab;
    let mut app = test_app_with_agent();
    let id = AgentId(0);

    dispatch(
        Action::OpenExtensionsModal {
            tab: ExtensionsTab::Marketplace,
            query: String::new(),
            trigger: fuigo_telemetry::events::ExtensionsModalTrigger::SlashCommand,
        },
        &mut app,
    );
    dispatch(
        Action::TaskComplete(TaskResult::MarketplaceListLoaded {
            agent_id: id,
            result: Ok(empty_marketplace_response()),
        }),
        &mut app,
    );

    // Nothing in flight: an action-triggered refetch goes out immediately.
    let effects = dispatch(
        Action::TaskComplete(TaskResult::PluginsActionResult {
            agent_id: id,
            result: Ok(success_outcome()),
        }),
        &mut app,
    );
    assert_eq!(count_marketplace_fetches(&effects), 1);
}

/// Paint agent `id` the way the app does: fork rows handed down, then a full draw (which syncs the tasks pane).
fn paint_agent(app: &mut AppView, id: AgentId) {
    crate::app::app_view::sync_fork_rows(&mut app.agents, id);
    let area = ratatui::layout::Rect::new(0, 0, 100, 30);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let _ = app.agents.get_mut(&id).unwrap().draw(
        area,
        &mut buf,
        &crate::actions::ActionRegistry::defaults(),
        &mut crate::scrollback::render::ScratchBuffer::new(),
        None,
        false,
        crate::app::agent_view::BannerSlotParams::none(),
        &crate::app::bundle::BundleState::default(),
        false,
        false,
        &mut Vec::new(),
        crate::app::agent_view::AppRenderParams::default(),
    );
}

fn x_key() -> crossterm::event::Event {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
}

/// Focus the tasks pane and select the row whose label starts with `prefix`.
fn select_task_row(app: &mut AppView, id: AgentId, prefix: &str) {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
    let registry = crate::actions::ActionRegistry::defaults();
    let agent = app.agents.get_mut(&id).unwrap();
    if !agent.tasks.overlay.visible {
        agent.tasks.overlay.toggle();
    }
    agent.set_active_pane(crate::views::agent::ActivePane::Tasks, true);
    for _ in 0..12 {
        if agent
            .tasks
            .selected_entry()
            .is_some_and(|e| crate::views::list_pane::ListItem::search_text(e).starts_with(prefix))
        {
            return;
        }
        let _ = agent.handle_input(
            &Event::Key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            &registry,
        );
    }
    panic!("no tasks-pane row starts with {prefix:?}");
}

/// Select the tasks-pane row whose label starts with `prefix`, then press `x` there.
fn press_x_on_task_row(app: &mut AppView, id: AgentId, prefix: &str) -> InputOutcome {
    select_task_row(app, id, prefix);
    app.agents
        .get_mut(&id)
        .unwrap()
        .handle_input(&x_key(), &crate::actions::ActionRegistry::defaults())
}

/// Review note: `x` on a fork whose turn runs stops that turn (`session/cancel` for the fork) and closes the tab in one press.
#[test]
fn fork_x_cancels_the_running_fork_turn_before_closing() {
    let mut app = three_agent_app();
    set_forked_from(&mut app, AgentId(1), AgentId(0));
    let fork = app.agents.get_mut(&AgentId(1)).unwrap();
    fork.display_name = Some("side quest".into());
    fork.session.session_id = Some("fork-sid".into());
    fork.session.state = crate::app::agent::AgentState::TurnRunning;
    paint_agent(&mut app, AgentId(0));
    let out = press_x_on_task_row(&mut app, AgentId(0), "Fork side quest");
    let InputOutcome::Action(action) = out else {
        panic!("x on a fork row gives an action, got {out:?}");
    };
    let effects = dispatch(action, &mut app);
    assert!(
        effects.iter().any(|e| matches!(
            e,
            Effect::CancelTurn { session_id, .. } if *session_id == "fork-sid".into()
        )),
        "the fork's turn is cancelled"
    );
    assert!(
        !app.agents.contains_key(&AgentId(1)),
        "the fork tab is closed"
    );
}

/// Review note: a fork with an unsent composer draft closes on the second `x`, through the app's confirm window, not the first.
#[test]
fn fork_x_with_an_unsent_draft_needs_a_second_press() {
    let mut app = three_agent_app();
    set_forked_from(&mut app, AgentId(1), AgentId(0));
    let fork = app.agents.get_mut(&AgentId(1)).unwrap();
    fork.display_name = Some("side quest".into());
    fork.prompt.set_text("unsent idea");
    paint_agent(&mut app, AgentId(0));
    select_task_row(&mut app, AgentId(0), "Fork side quest");
    if let InputOutcome::Action(action) = app.handle_input(&x_key()) {
        dispatch(action, &mut app);
    }
    assert!(
        app.agents.contains_key(&AgentId(1)),
        "the first x keeps a fork that holds a draft"
    );
    // The first x's own key release and a hover do not disarm the confirm
    {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
        };
        let _ = app.handle_input(&Event::Key(KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        )));
        let _ = app.handle_input(&Event::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        }));
    }
    let out = app.handle_input(&x_key());
    let InputOutcome::Action(action) = out else {
        panic!("the second x closes the fork, got {out:?}");
    };
    dispatch(action, &mut app);
    assert!(
        !app.agents.contains_key(&AgentId(1)),
        "the second x closes it"
    );
}

/// Review note: a click between the two presses disarms the fork-close confirm, so an `x` typed into the prompt keeps the fork and its draft.
#[test]
fn fork_x_confirm_is_cleared_by_a_click_on_the_prompt() {
    use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let mut app = three_agent_app();
    set_forked_from(&mut app, AgentId(1), AgentId(0));
    let fork = app.agents.get_mut(&AgentId(1)).unwrap();
    fork.display_name = Some("side quest".into());
    fork.prompt.set_text("unsent idea");
    paint_agent(&mut app, AgentId(0));
    select_task_row(&mut app, AgentId(0), "Fork side quest");
    let _ = app.handle_input(&x_key());
    assert!(
        app.pending_action.is_some(),
        "setup: the first x arms the confirm"
    );
    let prompt = app.agents[&AgentId(0)].pane_areas.prompt;
    assert!(prompt.area() > 0, "setup: the prompt was painted");
    let (column, row) = (prompt.x + 2, prompt.y + prompt.height / 2);
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
    ] {
        let _ = app.handle_input(&Event::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }
    assert_eq!(
        app.agents[&AgentId(0)].active_pane,
        crate::views::agent::ActivePane::Prompt,
        "the click focused the prompt"
    );
    if let InputOutcome::Action(action) = app.handle_input(&x_key()) {
        dispatch(action, &mut app);
    }
    assert!(
        app.agents.contains_key(&AgentId(1)),
        "an x typed after the click keeps the fork"
    );
    assert_eq!(
        app.agents[&AgentId(1)].prompt.text(),
        "unsent idea",
        "the fork's draft is kept"
    );
}

/// Review note: mid-turn `x` on the goal cancels in every state Ctrl+C does (wake, `/compact`, a cancel in flight), and the cancel keeps the draft.
#[test]
fn goal_x_cancels_in_every_ctrl_c_state_and_keeps_the_draft() {
    use crate::app::agent::{AgentCommand, AgentState};
    type SetBusy = fn(&mut crate::app::agent_view::AgentView);
    let busy: [(&str, SetBusy); 3] = [
        ("wake", |a| a.note_streaming_wake_turn("wake-1")),
        ("compact", |a| {
            a.session.state = AgentState::CommandRunning {
                command: AgentCommand::Compact,
                started_at: std::time::Instant::now(),
            }
        }),
        ("cancel in flight", |a| {
            a.session.state = AgentState::TurnCancelling
        }),
    ];
    for (label, set_busy) in busy {
        let mut app = test_app_with_agent();
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        agent.goal_state = Some(crate::app::agent::GoalDisplayState::test_stub());
        agent.prompt.set_text("keep this draft");
        set_busy(agent);
        paint_agent(&mut app, AgentId(0));
        let out = press_x_on_task_row(&mut app, AgentId(0), "Goal test goal");
        assert!(
            matches!(out, InputOutcome::Action(Action::CancelTurn)),
            "{label}: {out:?}"
        );
        let effects = dispatch(Action::CancelTurn, &mut app);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, Effect::CancelTurn { .. })),
            "{label}: the cancel goes out"
        );
        assert_eq!(
            app.agents[&AgentId(0)].prompt.text(),
            "keep this draft",
            "{label}: the draft survives"
        );
    }
}

/// W-TUI-102: the tasks pane lists the forks of this session; `x` on one closes its tab and leaves the view on this one.
#[test]
fn tasks_pane_lists_forks_and_x_closes_the_fork_tab() {
    let mut app = three_agent_app();
    set_forked_from(&mut app, AgentId(1), AgentId(0));
    app.agents.get_mut(&AgentId(1)).unwrap().display_name = Some("side quest".into());
    paint_agent(&mut app, AgentId(0));
    let out = press_x_on_task_row(&mut app, AgentId(0), "Fork side quest");
    let InputOutcome::Action(action) = out else {
        panic!("x on a fork row gives an action, got {out:?}");
    };
    assert!(
        matches!(action, Action::CloseForkTab(AgentId(1))),
        "{action:?}"
    );
    dispatch(action, &mut app);
    assert!(
        !app.agents.contains_key(&AgentId(1)),
        "the fork tab is closed"
    );
    assert!(
        app.agents.contains_key(&AgentId(2)),
        "an unrelated tab stays"
    );
    assert!(matches!(app.active_view, ActiveView::Agent(AgentId(0))));
    paint_agent(&mut app, AgentId(0));
    assert!(app.agents[&AgentId(0)].tasks.forks.is_empty());
}

/// W-TUI-102: the tasks pane lists the goal; `x` on it pauses a running goal and does nothing to a paused one.
#[test]
fn tasks_pane_lists_the_goal_and_x_pauses_it() {
    let mut app = test_app_with_agent();
    app.agents.get_mut(&AgentId(0)).unwrap().goal_state =
        Some(crate::app::agent::GoalDisplayState::test_stub());
    paint_agent(&mut app, AgentId(0));
    let out = press_x_on_task_row(&mut app, AgentId(0), "Goal test goal");
    assert!(
        matches!(&out, InputOutcome::Action(Action::SendSlashCommandPreservingDraft(c)) if c == "/goal pause"),
        "{out:?}"
    );
    // Mid-turn a queued `/goal pause` would wait for the turn: `x` stops the turn instead, which pauses the goal
    app.agents.get_mut(&AgentId(0)).unwrap().session.state =
        crate::app::agent::AgentState::TurnRunning;
    let out = press_x_on_task_row(&mut app, AgentId(0), "Goal test goal");
    assert!(
        matches!(out, InputOutcome::Action(Action::CancelTurn)),
        "{out:?}"
    );
    app.agents.get_mut(&AgentId(0)).unwrap().session.state = crate::app::agent::AgentState::Idle;
    app.agents
        .get_mut(&AgentId(0))
        .unwrap()
        .goal_state
        .as_mut()
        .unwrap()
        .status = crate::app::agent::GoalDisplayStatus::UserPaused;
    paint_agent(&mut app, AgentId(0));
    let out = press_x_on_task_row(&mut app, AgentId(0), "Goal test goal (Paused)");
    assert!(!matches!(out, InputOutcome::Action(_)), "{out:?}");
}
