use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use indexmap::IndexMap;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::app::app_view::InputOutcome;
use crate::views::credit_bar::CreditBalance;
use crate::views::dashboard::state::DashboardState;
use crate::views::usage_modal::{UsageInfoContext, UsageInfoModalState, UsageInfoTab};

fn session_less_modal(tab: UsageInfoTab) -> Box<UsageInfoModalState> {
    Box::new(UsageInfoModalState::new(
        tab,
        UsageInfoContext {
            session_id: None,
            usage_visible: true,
            chat_kind: false,
            billing_redirect_url: None,
            subscription_tier: Some("Pro".to_string()),
        },
    ))
}

fn key(code: KeyCode) -> Event {
    Event::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn render_with_modal(
    state: &mut DashboardState,
    area: Rect,
    credit_balance: Option<&CreditBalance>,
) -> String {
    let mut buf = Buffer::empty(area);
    let mut agents = IndexMap::new();
    let registry = crate::actions::ActionRegistry::defaults();
    let cursor = crate::views::dashboard::render_dashboard(
        &mut buf,
        area,
        state,
        &mut agents,
        &registry,
        None,
        &[],
        false,
        None,
        false,
        None,
        credit_balance,
    );
    assert!(
        cursor.is_none(),
        "the dispatch caret must hide while the modal owns input"
    );
    let mut content = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            if let Some(cell) = buf.cell((x, y)) {
                content.push_str(cell.symbol());
            }
        }
        content.push('\n');
    }
    content
}

#[test]
fn esc_closes_usage_modal() {
    let mut state = DashboardState::new();
    state.usage_modal = Some(session_less_modal(UsageInfoTab::UsageLimit));
    let reg = crate::actions::ActionRegistry::defaults();
    assert!(matches!(
        state.handle_input(&key(KeyCode::Esc), &reg),
        InputOutcome::Changed
    ));
    assert!(state.usage_modal.is_none());
}

/// Tab must reach the modal (tab cycle), not the dashboard's focus toggle.
#[test]
fn usage_modal_owns_keys_while_open() {
    let mut state = DashboardState::new();
    state.usage_modal = Some(session_less_modal(UsageInfoTab::UsageLimit));
    let reg = crate::actions::ActionRegistry::defaults();

    state.handle_input(&key(KeyCode::Char('x')), &reg);
    assert_eq!(state.dispatch.text(), "");

    assert!(matches!(
        state.handle_input(&key(KeyCode::Tab), &reg),
        InputOutcome::Changed
    ));
    assert_eq!(
        state.usage_modal.as_ref().unwrap().active_tab,
        UsageInfoTab::SessionInfo
    );
    assert!(state.usage_modal.is_some(), "Tab must not close the modal");
}

#[test]
fn close_button_click_closes_usage_modal() {
    let mut state = DashboardState::new();
    let mut modal = session_less_modal(UsageInfoTab::UsageLimit);
    modal.window.close_button_rect = Some(Rect::new(70, 2, 5, 1));
    state.usage_modal = Some(modal);
    let reg = crate::actions::ActionRegistry::defaults();
    let click = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 72,
        row: 2,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(
        state.handle_input(&click, &reg),
        InputOutcome::Changed
    ));
    assert!(state.usage_modal.is_none());
}

/// Mouse on a tab header switches tabs through the chrome (the router's `TabChanged` arm).
#[test]
fn tab_header_click_switches_tab() {
    let mut state = DashboardState::new();
    let mut modal = session_less_modal(UsageInfoTab::UsageLimit);
    modal.window.tab_rects = vec![
        Some(Rect::new(10, 2, 13, 1)),
        Some(Rect::new(25, 2, 11, 1)),
        Some(Rect::new(38, 2, 12, 1)),
    ];
    state.usage_modal = Some(modal);
    let reg = crate::actions::ActionRegistry::defaults();
    let click = Event::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 40,
        row: 2,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(
        state.handle_input(&click, &reg),
        InputOutcome::Changed
    ));
    let modal = state.usage_modal.as_ref().unwrap();
    assert_eq!(modal.active_tab, UsageInfoTab::SessionInfo);
}

#[test]
fn usage_modal_renders_allowance_from_app_balance() {
    let area = Rect::new(0, 0, 100, 30);
    let mut state = DashboardState::new();
    state.usage_modal = Some(session_less_modal(UsageInfoTab::UsageLimit));
    let balance = CreditBalance {
        usage_pct: 42.0,
        effective_usage_pct: 42.0,
        period_end_display: Some("May 29, 00:00".to_string()),
        pay_as_you_go: false,
        on_demand_cap_cents: None,
        on_demand_used_cents: None,
        prepaid_balance_cents: None,
        period_type: None,
        is_unified_billing_user: None,
    };

    let content = render_with_modal(&mut state, area, Some(&balance));
    assert!(content.contains("Usage limit"), "{content}");
    assert!(content.contains("(Pro)"), "{content}");
    assert!(content.contains("42%"), "{content}");
    assert!(content.contains("Resets: May 29, 00:00"), "{content}");
    assert!(
        !content.contains("Loading session usage"),
        "no session means no session-usage placeholder: {content}"
    );

    state
        .usage_modal
        .as_mut()
        .unwrap()
        .set_tab(UsageInfoTab::ContextUsage);
    let content = render_with_modal(&mut state, area, Some(&balance));
    assert!(content.contains("No active session."), "{content}");
}

#[test]
fn usage_modal_renders_loading_until_balance_arrives() {
    let area = Rect::new(0, 0, 100, 30);
    let mut state = DashboardState::new();
    let mut modal = session_less_modal(UsageInfoTab::UsageLimit);
    modal.billing_loading = true;
    state.usage_modal = Some(modal);

    let content = render_with_modal(&mut state, area, None);
    assert!(content.contains("Loading usage"), "{content}");
}

#[test]
fn usage_modal_renders_billing_error() {
    let area = Rect::new(0, 0, 100, 30);
    let mut state = DashboardState::new();
    let mut modal = session_less_modal(UsageInfoTab::UsageLimit);
    modal.billing_error = Some("proxy unreachable".to_string());
    state.usage_modal = Some(modal);

    let content = render_with_modal(&mut state, area, None);
    assert!(
        content.contains("Couldn't load usage: proxy unreachable"),
        "{content}"
    );
}

#[test]
fn usage_warnings_follow_session_state_and_single_result_boundary() {
    use crate::scrollback::block::RenderBlock;
    use crate::views::usage_modal::session_warnings;
    let mut agent = crate::app::agent_view::test_fixtures::make_agent();
    for tokens in [10_000, 10_000] {
        let text = "a".repeat(fuigo_token_estimation::estimate_chars(tokens) as usize);
        agent
            .scrollback
            .push_block(RenderBlock::tool_call_with_details(
                "tool", "summary", true, text,
            ));
    }
    assert!(session_warnings(&agent).is_empty());
    agent.session.models.reasoning_effort =
        Some(fuigo_shell::sampling::types::ReasoningEffort::Max);
    assert_eq!(session_warnings(&agent).len(), 1);
    agent
        .workflow_runs
        .push(crate::views::workflows::WorkflowRunSnapshot {
            run_id: "wf-gate".to_owned(),
            name: "gate".to_owned(),
            objective: "objective".to_owned(),
            status: "complete".into(),
            management_available: true,
            builtin: false,
            phases: Vec::new(),
            current_phase: None,
            agents: Vec::new(),
            agent_budget: None,
            agents_used: 0,
            agents_reserved: 0,
            agents_remaining: None,
            agent_usage_incomplete: false,
            active_agents: 0,
            elapsed_ms: 0,
            received_at: std::time::Instant::now(),
            pause_message: None,
            result_summary: None,
        });
    assert_eq!(session_warnings(&agent).len(), 2);
    let text = "a".repeat(fuigo_token_estimation::estimate_chars(10_001) as usize);
    agent
        .scrollback
        .push_block(RenderBlock::tool_call_with_details(
            "tool", "summary", true, text,
        ));
    let mut state = session_less_modal(UsageInfoTab::UsageLimit);
    assert!(state.warnings.is_empty());
    state.ctx.session_id = Some("s".into());
    state.warnings = session_warnings(&agent);
    assert_eq!(state.warnings.len(), 3);
    let mut dashboard = DashboardState::new();
    dashboard.usage_modal = Some(state);
    let content = render_with_modal(&mut dashboard, Rect::new(0, 0, 100, 30), None);
    for phrase in ["maximum", "Workflows ran", "10,000"] {
        assert!(content.contains(phrase));
    }
}
